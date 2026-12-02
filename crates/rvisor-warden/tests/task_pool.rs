#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for `WardenSpawner` thread pooling:
//! 1. Live full and delta STW snapshots and restores while parked worker threads
//!    exist: parked threads never appear in `manifest.live_tasks`, a page dirtied
//!    by an exited thread before parking is preserved in a delta snapshot, and
//!    teardown leaves zero live frames.
//! 2. Cross-task floating-point isolation across reused threads (same-space
//!    threads and child processes) against independently computed expectations.
//! 3. Cross-task `fs`/`gs` null-selector and `MXCSR` rounding-mode isolation on
//!    x86-64 `SeccompTrap`, `Ptrace`, and (when available) `Kvm`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions, SnapshotMode};

const HOST_ARCH: HostArch = if cfg!(target_arch = "x86_64") {
    HostArch::X86_64
} else {
    HostArch::Arm64
};

fn expected_fp_checksum(seed: u64) -> u64 {
    let mut a = (seed as f64) * 1.375 + 0.5;
    let mut b = (seed as f64) * 0.625 + 1.25;
    for i in 1..=64u64 {
        a = a * 1.000_976_562_5 + (i as f64) * 0.125;
        b += a * 0.0625;
    }
    a.to_bits() ^ b.to_bits().rotate_left(17)
}

const GUEST_SRC: &str = r#"
use std::env;
use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::Duration;

fn fp_checksum(seed: u64) -> u64 {
    let mut a = (seed as f64) * 1.375 + 0.5;
    let mut b = (seed as f64) * 0.625 + 1.25;
    for i in 1..=64u64 {
        a = a * 1.000_976_562_5 + (i as f64) * 0.125;
        b = b + a * 0.0625;
    }
    a.to_bits() ^ b.to_bits().rotate_left(17)
}

fn spawn_child(seed: u64, want: u64) {
    let status = Command::new("/guest")
        .arg("child")
        .arg(seed.to_string())
        .arg(want.to_string())
        .status()
        .expect("spawn child");
    assert!(status.success(), "child {seed} failed: {status}");
}

#[cfg(target_arch = "x86_64")]
fn run_fs_gs_mxcsr() {
    use core::arch::asm;
    use std::sync::atomic::{AtomicU32, AtomicU64};

    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_FS: u64 = 0x0000_0200;
    const CLONE_FILES: u64 = 0x0000_0400;
    const CLONE_SIGHAND: u64 = 0x0000_0800;
    const CLONE_THREAD: u64 = 0x0001_0000;
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const FLAGS: u64 = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SETTLS
        | CLONE_CHILD_CLEARTID;

    const TLS_SENTINEL: u64 = 0x5256_4953_4f52_544c;
    const GS_SENTINEL: u64 = 0x4753_5345_4e54_494e;
    const DEFAULT_MXCSR: u32 = 0x1f80;
    const MUTATED_MXCSR: u32 = 0x7f80;
    const SYS_ARCH_PRCTL: u64 = 158;
    const ARCH_SET_GS: u64 = 0x1001;

    #[repr(align(4096))]
    struct AlignedPage([u8; 4096]);

    let mut stack = Box::new(AlignedPage([0u8; 4096]));
    let mut tls = Box::new(AlignedPage([0u8; 4096]));
    let mut gs_tls = Box::new(AlignedPage([0u8; 4096]));
    tls.0[..8].copy_from_slice(&TLS_SENTINEL.to_ne_bytes());
    gs_tls.0[..8].copy_from_slice(&GS_SENTINEL.to_ne_bytes());

    let ctid = AtomicU32::new(0);
    let obs_fs0 = AtomicU64::new(0);
    let obs_gs0 = AtomicU64::new(0);
    let obs_mxcsr = AtomicU32::new(0);
    let mxcsr_mut: u32 = MUTATED_MXCSR;
    let mxcsr_def: u32 = DEFAULT_MXCSR;

    let stack_top = unsafe { stack.0.as_mut_ptr().add(4096) } as u64;
    let tls_addr = tls.0.as_ptr() as u64;
    let gs_addr = gs_tls.0.as_ptr() as u64;

    let set_gs_ret: i64;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") SYS_ARCH_PRCTL as i64 => set_gs_ret,
            in("rdi") ARCH_SET_GS,
            in("rsi") gs_addr,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    assert_eq!(set_gs_ret, 0, "parent ARCH_SET_GS failed: {set_gs_ret}");

    unsafe {
        asm!("ldmxcsr [{}]", in(reg) &mxcsr_def, options(nostack));
    }

    for _ in 0..4 {
        obs_fs0.store(0, Ordering::Release);
        obs_gs0.store(0, Ordering::Release);
        obs_mxcsr.store(0, Ordering::Release);

        ctid.store(1, Ordering::Release);
        let tid1: i64;
        unsafe {
            asm!(
                "syscall",
                "test rax, rax",
                "jnz 2f",
                "ldmxcsr dword ptr [r12]",
                "xor eax, eax",
                "mov fs, ax",
                "mov gs, ax",
                "mov eax, 60",
                "xor edi, edi",
                "syscall",
                "2:",
                inlateout("rax") 56i64 => tid1,
                in("rdi") FLAGS,
                in("rsi") stack_top,
                in("rdx") 0u64,
                in("r10") &ctid as *const AtomicU32 as u64,
                in("r8") tls_addr,
                in("r12") &mxcsr_mut as *const u32 as u64,
                out("rcx") _,
                out("r11") _,
            );
        }
        assert!(tid1 > 0, "clone task 1 failed: {tid1}");
        while ctid.load(Ordering::Acquire) != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(10));

        ctid.store(1, Ordering::Release);
        let tid2: i64;
        unsafe {
            asm!(
                "syscall",
                "test rax, rax",
                "jnz 2f",
                "mov rax, qword ptr fs:[0]",
                "mov qword ptr [r12], rax",
                "mov rax, qword ptr gs:[0]",
                "mov qword ptr [r14], rax",
                "stmxcsr dword ptr [r13]",
                "mov eax, 60",
                "xor edi, edi",
                "syscall",
                "2:",
                inlateout("rax") 56i64 => tid2,
                in("rdi") FLAGS,
                in("rsi") stack_top,
                in("rdx") 0u64,
                in("r10") &ctid as *const AtomicU32 as u64,
                in("r8") tls_addr,
                in("r12") &obs_fs0 as *const AtomicU64 as u64,
                in("r13") &obs_mxcsr as *const AtomicU32 as u64,
                in("r14") &obs_gs0 as *const AtomicU64 as u64,
                out("rcx") _,
                out("r11") _,
            );
        }
        assert!(tid2 > 0, "clone task 2 failed: {tid2}");
        while ctid.load(Ordering::Acquire) != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(10));

        assert_eq!(obs_fs0.load(Ordering::Acquire), TLS_SENTINEL);
        assert_eq!(obs_gs0.load(Ordering::Acquire), GS_SENTINEL);
        assert_eq!(obs_mxcsr.load(Ordering::Acquire), DEFAULT_MXCSR);
    }

    let clear_gs_ret: i64;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") SYS_ARCH_PRCTL as i64 => clear_gs_ret,
            in("rdi") ARCH_SET_GS,
            in("rsi") 0u64,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    assert_eq!(clear_gs_ret, 0, "clear ARCH_SET_GS failed: {clear_gs_ret}");

    let _ = std::io::stdout().write_all(b"FS_GS_MXCSR_OK\n");
    let _ = std::io::stdout().flush();
}

#[cfg(target_arch = "x86_64")]
fn detect_avx() -> bool {
    let ecx = core::arch::x86_64::__cpuid(1).ecx;
    if (ecx & ((1 << 27) | (1 << 28))) != ((1 << 27) | (1 << 28)) {
        return false;
    }
    let xcr0_lo: u32;
    unsafe {
        core::arch::asm!(
            "xgetbv",
            in("ecx") 0u32,
            out("eax") xcr0_lo,
            out("edx") _,
            options(nomem, nostack),
        );
    }
    (xcr0_lo & 0x6) == 0x6
}

#[cfg(target_arch = "x86_64")]
fn run_vcpu_leak_check() {
    use core::arch::asm;
    use core::mem::offset_of;
    use std::sync::atomic::AtomicU32;

    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_FS: u64 = 0x0000_0200;
    const CLONE_FILES: u64 = 0x0000_0400;
    const CLONE_SIGHAND: u64 = 0x0000_0800;
    const CLONE_THREAD: u64 = 0x0001_0000;
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const SIGCHLD: u64 = 17;
    const THREAD_FLAGS: u64 = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SETTLS
        | CLONE_CHILD_CLEARTID;
    const FORK_FLAGS: u64 = CLONE_SETTLS | SIGCHLD;

    const POISON_FS_SENTINEL: u64 = 0xAAAA_BBBB_CCCC_DDDD;
    const POISON_GS_SENTINEL: u64 = 0x1111_2222_3333_4444;
    const FRESH_FS_SENTINEL: u64 = 0x5555_6666_7777_8888;
    const DEFAULT_MXCSR: u32 = 0x1f80;
    const POISON_MXCSR: u32 = 0x7f80;
    const DEFAULT_FCW: u16 = 0x037f;
    const POISON_FCW: u16 = 0x0f7f;

    #[repr(align(4096))]
    struct AlignedPage([u8; 4096]);

    #[repr(C, align(32))]
    struct LeakCtx {
        poison_vec: [u8; 256],
        obs_vec: [u8; 256],
        poison_f64: f64,
        poison_gs_base: u64,
        poison_fs_sentinel: u64,
        poison_gs_sentinel: u64,
        obs_fs0: u64,
        obs_fs_base: u64,
        obs_gs_base: u64,
        poison_mxcsr: u32,
        default_mxcsr: u32,
        obs_mxcsr: u32,
        has_avx: u32,
        poison_fcw: u16,
        obs_fcw: u16,
        obs_fsw: u16,
        _pad: u16,
    }

    let has_avx = detect_avx();
    let mut stack = Box::new(AlignedPage([0u8; 4096]));
    let mut poison_page = Box::new(AlignedPage([0u8; 4096]));
    let mut fresh_page = Box::new(AlignedPage([0u8; 4096]));
    poison_page.0[..8].copy_from_slice(&POISON_FS_SENTINEL.to_ne_bytes());
    poison_page.0[8..16].copy_from_slice(&POISON_GS_SENTINEL.to_ne_bytes());
    fresh_page.0[..8].copy_from_slice(&FRESH_FS_SENTINEL.to_ne_bytes());

    // MAP_SHARED | MAP_ANONYMOUS page so both CLONE_THREAD and cross-space fork write to it.
    let shared_addr: i64;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") 9i64 => shared_addr,
            in("rdi") 0u64,
            in("rsi") 4096u64,
            in("rdx") 3u64,
            in("r10") 0x21u64,
            in("r8") (-1i64) as u64,
            in("r9") 0u64,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    assert!(shared_addr > 0, "mmap shared ctx failed: {shared_addr}");
    let ctx_addr = shared_addr as u64;
    let poison_page_addr = poison_page.0.as_ptr() as u64;
    let fresh_page_addr = fresh_page.0.as_ptr() as u64;
    let stack_top = unsafe { stack.0.as_mut_ptr().add(4096) } as u64;

    unsafe {
        let c = &mut *(ctx_addr as *mut LeakCtx);
        for (i, b) in c.poison_vec.iter_mut().enumerate() {
            let v = ((i as u8).wrapping_mul(37)) ^ 0xA5;
            *b = if v == 0 { 0x5A } else { v };
        }
        c.poison_f64 = 123_456.789;
        c.poison_gs_base = poison_page_addr + 8;
        c.poison_fs_sentinel = POISON_FS_SENTINEL;
        c.poison_gs_sentinel = POISON_GS_SENTINEL;
        c.poison_mxcsr = POISON_MXCSR;
        c.default_mxcsr = DEFAULT_MXCSR;
        c.has_avx = u32::from(has_avx);
        c.poison_fcw = POISON_FCW;
    }

    let ctid = AtomicU32::new(0);

    let spawn_poison = |flags: u64, use_ctid: bool| -> i64 {
        let ctid_ptr = if use_ctid {
            ctid.store(1, Ordering::Release);
            &ctid as *const AtomicU32 as u64
        } else {
            0
        };
        let tid: i64;
        unsafe {
            asm!(
                "syscall",
                "test rax, rax",
                "jnz 9f",
                "mov eax, 158",
                "mov edi, 0x1001",
                "mov rsi, qword ptr [r12 + {off_gs_base}]",
                "syscall",
                "test rax, rax",
                "jnz 8f",
                "mov rax, qword ptr fs:[0]",
                "cmp rax, qword ptr [r12 + {off_fs_sent}]",
                "jne 8f",
                "mov rax, qword ptr gs:[0]",
                "cmp rax, qword ptr [r12 + {off_gs_sent}]",
                "jne 8f",
                "fninit",
                "fldcw word ptr [r12 + {off_fcw}]",
                "fld qword ptr [r12 + {off_f64}]",
                "ldmxcsr dword ptr [r12 + {off_mxcsr}]",
                "cmp dword ptr [r12 + {off_avx}], 0",
                "je 3f",
                "vmovdqu ymm0, ymmword ptr [r12 + 0]",
                "vmovdqu ymm1, ymmword ptr [r12 + 32]",
                "vmovdqu ymm2, ymmword ptr [r12 + 64]",
                "vmovdqu ymm3, ymmword ptr [r12 + 96]",
                "vmovdqu ymm4, ymmword ptr [r12 + 128]",
                "vmovdqu ymm5, ymmword ptr [r12 + 160]",
                "vmovdqu ymm6, ymmword ptr [r12 + 192]",
                "vmovdqu ymm7, ymmword ptr [r12 + 224]",
                "jmp 4f",
                "3:",
                "movdqu xmm0, xmmword ptr [r12 + 0]",
                "movdqu xmm1, xmmword ptr [r12 + 16]",
                "movdqu xmm2, xmmword ptr [r12 + 32]",
                "movdqu xmm3, xmmword ptr [r12 + 48]",
                "movdqu xmm4, xmmword ptr [r12 + 64]",
                "movdqu xmm5, xmmword ptr [r12 + 80]",
                "movdqu xmm6, xmmword ptr [r12 + 96]",
                "movdqu xmm7, xmmword ptr [r12 + 112]",
                "4:",
                "mov eax, 60",
                "xor edi, edi",
                "syscall",
                "8:",
                "mov eax, 231",
                "mov edi, 11",
                "syscall",
                "9:",
                off_gs_base = const offset_of!(LeakCtx, poison_gs_base),
                off_fs_sent = const offset_of!(LeakCtx, poison_fs_sentinel),
                off_gs_sent = const offset_of!(LeakCtx, poison_gs_sentinel),
                off_fcw = const offset_of!(LeakCtx, poison_fcw),
                off_f64 = const offset_of!(LeakCtx, poison_f64),
                off_mxcsr = const offset_of!(LeakCtx, poison_mxcsr),
                off_avx = const offset_of!(LeakCtx, has_avx),
                inlateout("rax") 56i64 => tid,
                in("rdi") flags,
                in("rsi") stack_top,
                in("rdx") 0u64,
                in("r10") ctid_ptr,
                in("r8") poison_page_addr,
                in("r12") ctx_addr,
                out("rcx") _,
                out("r11") _,
            );
        }
        tid
    };

    let spawn_probe = |flags: u64, use_ctid: bool| -> i64 {
        let ctid_ptr = if use_ctid {
            ctid.store(1, Ordering::Release);
            &ctid as *const AtomicU32 as u64
        } else {
            0
        };
        let tid: i64;
        unsafe {
            asm!(
                "fninit",
                "ldmxcsr dword ptr [r12 + {off_def_mxcsr}]",
                "cmp dword ptr [r12 + {off_avx}], 0",
                "je 5f",
                "vzeroall",
                "jmp 6f",
                "5:",
                "pxor xmm0, xmm0",
                "pxor xmm1, xmm1",
                "pxor xmm2, xmm2",
                "pxor xmm3, xmm3",
                "pxor xmm4, xmm4",
                "pxor xmm5, xmm5",
                "pxor xmm6, xmm6",
                "pxor xmm7, xmm7",
                "pxor xmm8, xmm8",
                "pxor xmm9, xmm9",
                "pxor xmm10, xmm10",
                "pxor xmm11, xmm11",
                "pxor xmm12, xmm12",
                "pxor xmm13, xmm13",
                "pxor xmm14, xmm14",
                "pxor xmm15, xmm15",
                "6:",
                "mov eax, 56",
                "syscall",
                "test rax, rax",
                "jnz 9f",
                "cmp dword ptr [r12 + {off_avx}], 0",
                "je 3f",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 0], ymm0",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 32], ymm1",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 64], ymm2",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 96], ymm3",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 128], ymm4",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 160], ymm5",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 192], ymm6",
                "vmovdqu ymmword ptr [r12 + {off_obs_vec} + 224], ymm7",
                "jmp 4f",
                "3:",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 0], xmm0",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 16], xmm1",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 32], xmm2",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 48], xmm3",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 64], xmm4",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 80], xmm5",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 96], xmm6",
                "movdqu xmmword ptr [r12 + {off_obs_vec} + 112], xmm7",
                "4:",
                "stmxcsr dword ptr [r12 + {off_obs_mxcsr}]",
                "fnstcw word ptr [r12 + {off_obs_fcw}]",
                "fnstsw word ptr [r12 + {off_obs_fsw}]",
                "mov rax, qword ptr fs:[0]",
                "mov qword ptr [r12 + {off_obs_fs0}], rax",
                "mov eax, 158",
                "mov edi, 0x1003",
                "lea rsi, [r12 + {off_obs_fs_base}]",
                "syscall",
                "mov eax, 158",
                "mov edi, 0x1004",
                "lea rsi, [r12 + {off_obs_gs_base}]",
                "syscall",
                "mov eax, 60",
                "xor edi, edi",
                "syscall",
                "9:",
                off_def_mxcsr = const offset_of!(LeakCtx, default_mxcsr),
                off_avx = const offset_of!(LeakCtx, has_avx),
                off_obs_vec = const offset_of!(LeakCtx, obs_vec),
                off_obs_mxcsr = const offset_of!(LeakCtx, obs_mxcsr),
                off_obs_fcw = const offset_of!(LeakCtx, obs_fcw),
                off_obs_fsw = const offset_of!(LeakCtx, obs_fsw),
                off_obs_fs0 = const offset_of!(LeakCtx, obs_fs0),
                off_obs_fs_base = const offset_of!(LeakCtx, obs_fs_base),
                off_obs_gs_base = const offset_of!(LeakCtx, obs_gs_base),
                out("rax") tid,
                in("rdi") flags,
                in("rsi") stack_top,
                in("rdx") 0u64,
                in("r10") ctid_ptr,
                in("r8") fresh_page_addr,
                in("r12") ctx_addr,
                out("rcx") _,
                out("r11") _,
                out("xmm0") _,
                out("xmm1") _,
                out("xmm2") _,
                out("xmm3") _,
                out("xmm4") _,
                out("xmm5") _,
                out("xmm6") _,
                out("xmm7") _,
                out("xmm8") _,
                out("xmm9") _,
                out("xmm10") _,
                out("xmm11") _,
                out("xmm12") _,
                out("xmm13") _,
                out("xmm14") _,
                out("xmm15") _,
            );
        }
        tid
    };

    let wait_pid = |pid: i64| {
        let mut status: i32 = -1;
        let ret: i64;
        unsafe {
            asm!(
                "syscall",
                inlateout("rax") 61i64 => ret,
                in("rdi") pid as u64,
                in("rsi") &mut status as *mut i32 as u64,
                in("rdx") 0u64,
                in("r10") 0u64,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        assert_eq!(ret, pid, "wait4({pid}) failed: {ret}");
        assert_eq!(status, 0, "child {pid} exited with status {status:#x}");
    };

    let verify_obs = |label: &str| {
        let c = unsafe { &*(ctx_addr as *const LeakCtx) };
        assert_eq!(c.obs_fs0, FRESH_FS_SENTINEL, "{label}: fs:[0] leaked");
        assert_eq!(c.obs_fs_base, fresh_page_addr, "{label}: fs_base leaked");
        assert_eq!(c.obs_gs_base, 0, "{label}: gs_base leaked");
        assert_eq!(c.obs_mxcsr, DEFAULT_MXCSR, "{label}: MXCSR leaked");
        assert_eq!(c.obs_fcw, DEFAULT_FCW, "{label}: x87 FCW leaked");
        assert_eq!(c.obs_fsw & 0x3800, 0, "{label}: x87 stack TOP leaked");
        let check_len = if has_avx { 256 } else { 128 };
        assert!(
            c.obs_vec[..check_len].iter().all(|&b| b == 0),
            "{label}: SSE/AVX vector register leaked: {:?}",
            &c.obs_vec[..check_len]
        );
    };

    // Phase 1: same-space CLONE_THREAD reuse (1 idle pooled thread).
    for round in 0..4 {
        let tid_a = spawn_poison(THREAD_FLAGS, true);
        assert!(tid_a > 0, "thread poison round {round} failed: {tid_a}");
        while ctid.load(Ordering::Acquire) != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(20));

        unsafe {
            let c = &mut *(ctx_addr as *mut LeakCtx);
            c.obs_vec.fill(0xCC);
            c.obs_fs0 = 0;
            c.obs_fs_base = u64::MAX;
            c.obs_gs_base = u64::MAX;
            c.obs_mxcsr = 0;
            c.obs_fcw = 0;
            c.obs_fsw = 0xffff;
        }

        let tid_b = spawn_probe(THREAD_FLAGS, true);
        assert!(tid_b > 0, "thread probe round {round} failed: {tid_b}");
        while ctid.load(Ordering::Acquire) != 0 {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(20));
        verify_obs(&format!("thread round {round}"));
    }

    // Phase 2: cross-space fork reuse (same single parked thread/vCPU, new AddressSpace).
    for round in 0..2 {
        let pid_a = spawn_poison(FORK_FLAGS, false);
        assert!(pid_a > 0, "fork poison round {round} failed: {pid_a}");
        wait_pid(pid_a);
        thread::sleep(Duration::from_millis(20));

        unsafe {
            let c = &mut *(ctx_addr as *mut LeakCtx);
            c.obs_vec.fill(0xCC);
            c.obs_fs0 = 0;
            c.obs_fs_base = u64::MAX;
            c.obs_gs_base = u64::MAX;
            c.obs_mxcsr = 0;
            c.obs_fcw = 0;
            c.obs_fsw = 0xffff;
        }

        let pid_b = spawn_probe(FORK_FLAGS, false);
        assert!(pid_b > 0, "fork probe round {round} failed: {pid_b}");
        wait_pid(pid_b);
        thread::sleep(Duration::from_millis(20));
        verify_obs(&format!("fork round {round}"));
    }

    unsafe {
        let _ret: i64;
        asm!(
            "syscall",
            inlateout("rax") 11i64 => _ret,
            in("rdi") shared_addr as u64,
            in("rsi") 4096u64,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }

    let line = format!("VCPU_LEAK_OK avx={}\n", u8::from(has_avx));
    let _ = std::io::stdout().write_all(line.as_bytes());
    let _ = std::io::stdout().flush();
}

#[repr(align(4096))]
struct AlignedAtomicPage([AtomicU8; 4096]);

fn run_delta_snapshot() {
    let page = Arc::new(AlignedAtomicPage(std::array::from_fn(|_| AtomicU8::new(0x11))));

    let _ = std::io::stdout().write_all(b"BASE_READY\n");
    let _ = std::io::stdout().flush();

    for _ in 0..50 {
        thread::sleep(Duration::from_millis(10));
    }

    let worker_page = Arc::clone(&page);
    thread::spawn(move || {
        for b in &worker_page.0 {
            b.store(0xA5, Ordering::Release);
        }
    })
    .join()
    .expect("dirty worker join");
    thread::sleep(Duration::from_millis(10));

    let _ = std::io::stdout().write_all(b"DIRTY_PARKED\n");
    let _ = std::io::stdout().flush();

    for _ in 0..60 {
        thread::sleep(Duration::from_millis(10));
    }

    assert!(page.0.iter().all(|b| b.load(Ordering::Acquire) == 0xA5));
    let _ = std::io::stdout().write_all(b"DELTA_RESTORE_OK\n");
    let _ = std::io::stdout().flush();
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("child") {
        let seed: u64 = args[2].parse().expect("seed");
        let want: u64 = args[3].parse().expect("want");
        assert_eq!(fp_checksum(seed), want);
        std::process::exit(0);
    }

    if args.get(1).map(String::as_str) == Some("fp_churn") {
        let mut total = 0u64;
        for round in 0..8u64 {
            let handles: Vec<_> = (0..3u64)
                .map(|i| {
                    let s = round * 10 + i + 1;
                    thread::spawn(move || fp_checksum(s))
                })
                .collect();
            for (i, h) in handles.into_iter().enumerate() {
                let s = round * 10 + (i as u64) + 1;
                let got = h.join().unwrap();
                assert_eq!(got, fp_checksum(s));
                total ^= got.rotate_left((s & 63) as u32);
            }
            let child_seed = round + 100;
            let child_want = fp_checksum(child_seed);
            spawn_child(child_seed, child_want);
            total ^= child_want.rotate_left((child_seed & 63) as u32);
        }
        let line = format!("FP_CHURN_OK {total}\n");
        let _ = std::io::stdout().write_all(line.as_bytes());
        let _ = std::io::stdout().flush();
        return;
    }

    if args.get(1).map(String::as_str) == Some("delta_snapshot") {
        run_delta_snapshot();
        return;
    }

    #[cfg(target_arch = "x86_64")]
    if args.get(1).map(String::as_str) == Some("fs_gs_mxcsr") {
        run_fs_gs_mxcsr();
        return;
    }

    #[cfg(target_arch = "x86_64")]
    if args.get(1).map(String::as_str) == Some("vcpu_leak") {
        run_vcpu_leak_check();
        return;
    }

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4u64)
        .map(|i| {
            let b = Arc::clone(&barrier);
            thread::spawn(move || {
                b.wait();
                fp_checksum(i + 1)
            })
        })
        .collect();
    for (i, h) in handles.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), fp_checksum((i as u64) + 1));
    }
    for i in 0..4u64 {
        let s = i + 10;
        let h = thread::spawn(move || fp_checksum(s));
        assert_eq!(h.join().unwrap(), fp_checksum(s));
    }

    let _ = std::io::stdout().write_all(b"PARKED_READY\n");
    let _ = std::io::stdout().flush();

    for _ in 0..60 {
        thread::sleep(Duration::from_millis(10));
    }

    for i in 0..4u64 {
        let s = i + 20;
        let h = thread::spawn(move || fp_checksum(s));
        assert_eq!(h.join().unwrap(), fp_checksum(s));
    }
    let _ = std::io::stdout().write_all(b"AFTER_RESTORE_OK\n");
    let _ = std::io::stdout().flush();
}
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ConsoleCapture {
    buf: Arc<(Mutex<Vec<u8>>, Condvar)>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleCapture {
    fn new() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let sink = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |bytes: &[u8]| {
            let (m, cv) = &*sink;
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(bytes);
            cv.notify_all();
        })));
        Self { buf, _lock: lock }
    }

    fn clear(&self) {
        let (m, _) = &*self.buf;
        m.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn text(&self) -> String {
        let (m, _) = &*self.buf;
        String::from_utf8_lossy(&m.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (m, cv) = &*self.buf;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if String::from_utf8_lossy(&g).contains(needle) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for ConsoleCapture {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn compile_guest(dir: &Path) -> (PathBuf, Vec<u8>) {
    let src = dir.join("guest.rs");
    let rootfs = dir.join("rootfs");
    fs::create_dir_all(&rootfs).expect("create rootfs");
    let bin = rootfs.join("guest");
    fs::write(&src, GUEST_SRC).expect("write guest source");

    let target = if cfg!(target_arch = "x86_64") {
        "x86_64-unknown-linux-musl"
    } else {
        "aarch64-unknown-linux-musl"
    };
    let status = Command::new("rustc")
        .args([
            "--edition=2024",
            "--target",
            target,
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&bin)
        .arg(&src)
        .status()
        .expect("compile static musl guest binary");
    assert!(status.success(), "rustc failed: {status}");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod guest");
    let bytes = fs::read(&bin).expect("read compiled guest");
    (rootfs, bytes)
}

fn available_backends() -> Vec<PlatformBackend> {
    let mut backends = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    if cfg!(target_arch = "x86_64")
        && fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    {
        backends.push(PlatformBackend::Kvm);
    }
    backends
}

#[test]
fn live_snapshot_and_restore_with_parked_task_threads_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-snap");
    let (_rootfs, elf) = compile_guest(dir.path());

    for (idx, backend) in available_backends().into_iter().enumerate() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"snapshot".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb = RunningSandbox::launch_on_backend(backend, boot).expect("launch guest");
        assert!(
            console.wait_for("PARKED_READY\n", Duration::from_secs(30)),
            "{backend:?}: guest never reached PARKED_READY; output={:?}",
            console.text()
        );

        let store: Arc<dyn BlobStore> = Arc::new(
            LocalDirStore::open(dir.path().join(format!("blobs-{idx}")))
                .expect("open LocalDirStore"),
        );
        let committed = sb
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(JobId::new(1, 400 + idx as u64), HOST_ARCH),
            )
            .expect("snapshot_live with parked threads");

        assert_eq!(
            committed.manifest.live_tasks.len(),
            1,
            "{backend:?}: parked threads must not appear in manifest.live_tasks"
        );
        assert_eq!(
            committed.manifest.live_tasks[0].tid, 1,
            "{backend:?}: only init task (tid 1) should be captured"
        );

        sb.send_sigkill().expect("SIGKILL original");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("original exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::Signaled {
                signo: SIGKILL,
                core_dump: false
            }),
            "{backend:?}"
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");

        console.clear();
        let restore_opts = RestoreOptions::clone_sandbox(1, JobId::new(1, 500 + idx as u64), None);
        let (mut restored, _) = RunningSandbox::restore_on_backend(
            backend,
            &store,
            &committed.manifest_id,
            restore_opts,
        )
        .expect("restore_on_backend");
        let restored_done = restored
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("restored guest exited");
        assert_eq!(
            restored_done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: restored guest failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("AFTER_RESTORE_OK\n"),
            "{backend:?}: missing AFTER_RESTORE_OK; output={:?}",
            console.text()
        );
        assert_eq!(restored_done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[test]
fn delta_snapshot_after_parked_task_dirties_page_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-delta");
    let (_rootfs, elf) = compile_guest(dir.path());

    for (idx, backend) in available_backends().into_iter().enumerate() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"delta_snapshot".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb =
            RunningSandbox::launch_on_backend(backend, boot).expect("launch delta_snapshot guest");
        assert!(
            console.wait_for("BASE_READY\n", Duration::from_secs(30)),
            "{backend:?}: guest never reached BASE_READY; output={:?}",
            console.text()
        );

        let store: Arc<dyn BlobStore> = Arc::new(
            LocalDirStore::open(dir.path().join(format!("delta-blobs-{idx}")))
                .expect("open LocalDirStore"),
        );
        let job_id = JobId::new(1, 600 + idx as u64);
        let full = sb
            .snapshot_live(&store, CaptureOptions::durable_full(job_id, HOST_ARCH))
            .expect("base full snapshot");
        assert_eq!(full.manifest.mode, SnapshotMode::Full, "{backend:?}");
        assert!(
            !console.text().contains("DIRTY_PARKED\n"),
            "{backend:?}: worker dirtied page before full snapshot finished"
        );

        assert!(
            console.wait_for("DIRTY_PARKED\n", Duration::from_secs(30)),
            "{backend:?}: guest never reached DIRTY_PARKED; output={:?}",
            console.text()
        );

        let delta = sb
            .snapshot_live(&store, CaptureOptions::durable_delta(job_id, HOST_ARCH))
            .expect("delta snapshot after parked task dirtied page");
        assert_eq!(delta.manifest.mode, SnapshotMode::Delta, "{backend:?}");
        assert_eq!(
            delta.manifest.parent_manifest,
            Some(full.manifest_id),
            "{backend:?}"
        );
        assert_eq!(
            delta.manifest.live_tasks.len(),
            1,
            "{backend:?}: parked thread must not appear in delta manifest.live_tasks"
        );

        sb.send_sigkill().expect("SIGKILL original");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("original exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::Signaled {
                signo: SIGKILL,
                core_dump: false
            }),
            "{backend:?}"
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");

        console.clear();
        let restore_opts = RestoreOptions::clone_sandbox(1, JobId::new(1, 700 + idx as u64), None);
        let (mut restored, _) =
            RunningSandbox::restore_on_backend(backend, &store, &delta.manifest_id, restore_opts)
                .expect("restore delta snapshot");
        let restored_done = restored
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("restored delta guest exited");
        assert_eq!(
            restored_done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: restored delta guest failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("DELTA_RESTORE_OK\n"),
            "{backend:?}: missing DELTA_RESTORE_OK; output={:?}",
            console.text()
        );
        assert_eq!(restored_done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[test]
fn cross_task_fp_isolation_on_reused_threads() {
    let dir = TempDir::new("rvisor-task-pool-fp");
    let (rootfs, elf) = compile_guest(dir.path());

    let mut expected_total = 0u64;
    for round in 0..8u64 {
        for i in 0..3u64 {
            let s = round * 10 + i + 1;
            expected_total ^= expected_fp_checksum(s).rotate_left((s & 63) as u32);
        }
        let child_seed = round + 100;
        expected_total ^= expected_fp_checksum(child_seed).rotate_left((child_seed & 63) as u32);
    }
    let expected_line = format!("FP_CHURN_OK {expected_total}\n");

    for backend in available_backends() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"fp_churn".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let fs_cfg = SandboxFsConfig::with_root(RootSource::HostDir(rootfs.clone()));
        let mut sb =
            RunningSandbox::launch_with_fs(backend, boot, fs_cfg).expect("launch fp_churn");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(60))
            .expect("fp_churn exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: fp_churn failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains(&expected_line),
            "{backend:?}: missing {expected_line:?}; output={:?}",
            console.text()
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn cross_task_fs_gs_mxcsr_isolation_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-fs-gs-mxcsr");
    let (_rootfs, elf) = compile_guest(dir.path());

    for backend in available_backends() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"fs_gs_mxcsr".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb =
            RunningSandbox::launch_on_backend(backend, boot).expect("launch fs_gs_mxcsr guest");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("fs_gs_mxcsr guest exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: fs_gs_mxcsr failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("FS_GS_MXCSR_OK\n"),
            "{backend:?}: missing FS_GS_MXCSR_OK; output={:?}",
            console.text()
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn reused_vcpu_leaks_no_guest_state_across_backends() {
    let dir = TempDir::new("rvisor-task-pool-vcpu-leak");
    let (_rootfs, elf) = compile_guest(dir.path());

    for backend in available_backends() {
        let console = ConsoleCapture::new();
        let boot = ResolvedColdBoot {
            rootfs: None,
            elf_bytes: elf.clone(),
            argv: vec![b"/guest".to_vec(), b"vcpu_leak".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        };
        let mut sb =
            RunningSandbox::launch_on_backend(backend, boot).expect("launch vcpu_leak guest");
        let done = sb
            .recv_completion_timeout(Duration::from_secs(30))
            .expect("vcpu_leak guest exited");
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: vcpu_leak failed; output={:?}",
            console.text()
        );
        assert!(
            console.text().contains("VCPU_LEAK_OK "),
            "{backend:?}: missing VCPU_LEAK_OK; output={:?}",
            console.text()
        );
        assert_eq!(done.live_frames_after_teardown, 0, "{backend:?}");
    }
}
