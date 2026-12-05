//! AArch64 timer/ESR helpers, sealed stub code `memfd`, and seccomp BPF filter
//! builders for vCPU, MM, and no-clone filters.

use core::arch::asm;
use std::sync::{Mutex, OnceLock};

use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_core::{Access, PlatformError};

use super::super::common::{
    BPF_JMP_JEQ_K, BPF_JMP_JGE_K, BPF_LD_W_ABS, BPF_RET_K, F_ADD_SEALS, F_SEAL_GROW, F_SEAL_SEAL,
    F_SEAL_SHRINK, F_SEAL_WRITE, FALLBACK_MAX_FD_CAP, MFD_ALLOW_SEALING, MSG_PEEK_DONTWAIT,
    RLIMIT_NOFILE, RLimit, SECCOMP_DATA_ARCH, SECCOMP_DATA_ARGS0_HI, SECCOMP_DATA_ARGS0_LO,
    SECCOMP_DATA_ARGS1_HI, SECCOMP_DATA_ARGS1_LO, SECCOMP_DATA_ARGS3_HI, SECCOMP_DATA_ARGS3_LO,
    SECCOMP_DATA_ARGS4_HI, SECCOMP_DATA_ARGS4_LO, SECCOMP_DATA_IP_HI, SECCOMP_DATA_IP_LO,
    SECCOMP_DATA_NR, SECCOMP_RET_ALLOW, SECCOMP_RET_KILL_PROCESS, SECCOMP_RET_TRAP,
    SECCOMP_RET_USER_NOTIF, SECCOMP_SET_MODE_FILTER, SockFilter, SockFprog, create_memfd,
    errno_to_platform_error, open_readonly_memfd,
};
use super::abi::{
    AUDIT_ARCH_AARCH64, CLONE_VCPU_FLAGS, MAX_BPF_INSNS, MM_ALLOWED_SYSCALLS, NOCLONE_BPF_INSNS,
    STUB_BASE_SLOT_MASK, STUB_CODE_SIZE, STUB_REPLY_FD, STUB_SOCK_FD, ShmControl,
    TRAP_DATA_NEG_514, TRAP_DATA_NEG_516, TRAP_DATA_NORMAL, TRAP_DATA_ZERO_514, TRAP_DATA_ZERO_516,
    VCPU_ALLOWED_SYSCALLS,
};
use super::stub_asm::{
    __rvisor_arm64_stub_code_end, __rvisor_arm64_stub_code_start, __rvisor_arm64_stub_entry,
    __rvisor_arm64_stub_mm_start, __rvisor_arm64_stub_vcpu_futex_ret,
    __rvisor_arm64_stub_vcpu_start,
};
use crate::host::OwnedFd;
use crate::sys;

#[inline]
pub(super) fn read_cntfrq() -> u64 {
    let freq: u64;
    // SAFETY: `cntfrq_el0` is readable from EL0 on Linux arm64.
    unsafe {
        asm!("mrs {f}, cntfrq_el0", f = out(reg) freq, options(nomem, nostack, preserves_flags));
    }
    freq
}

#[inline]
pub(super) fn read_cntvct() -> u64 {
    let val: u64;
    // SAFETY: `cntvct_el0` is readable from EL0 on Linux arm64.
    unsafe {
        asm!("mrs {v}, cntvct_el0", v = out(reg) val, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
pub(super) fn spin_ns_to_ticks(spin_ns: u64) -> u64 {
    if spin_ns == 0 {
        return 0;
    }
    let freq = read_cntfrq();
    if freq == 0 {
        return 0;
    }
    let ticks = ((spin_ns as u128) * (freq as u128)) / 1_000_000_000u128;
    u64::try_from(ticks)
        .unwrap_or(1u64 << 62)
        .clamp(1, 1u64 << 62)
}

/// Decode arm64 `ESR_EL1` (`ESR_MAGIC` signal context) into precise [`Access`].
///
/// Matches Linux `arch/arm64/mm/fault.c::is_write_abort`: Data Abort (`EC = 0x24`)
/// reports [`Access::WRITE`] only when `WnR` (bit 6) is set and `CM` (bit 8, cache
/// maintenance) is clear. On ARMv8, EL0 cache-maintenance instructions (`DC CVAU`,
/// `DC CVAC`, `DC CIVAC`, `DC CVAP`) set both `WnR = 1` and `CM = 1` even though
/// they only require read permission, whereas `DC ZVA` sets `WnR = 1, CM = 0` and
/// remains [`Access::WRITE`].
#[inline]
pub(super) fn decode_arm64_esr(esr: u64) -> Access {
    const ESR_ELX_WNR: u64 = 1 << 6;
    const ESR_ELX_CM: u64 = 1 << 8;
    let ec = (esr >> 26) & 0x3f;
    match ec {
        // Instruction Abort from a lower Exception level (EL0).
        0x20 => Access::EXEC,
        // Data Abort from a lower Exception level (EL0).
        0x24 => {
            if (esr & ESR_ELX_WNR) != 0 && (esr & ESR_ELX_CM) == 0 {
                Access::WRITE
            } else {
                Access::READ
            }
        }
        _ => Access::UNKNOWN,
    }
}

/// Shared sealed read-only `memfd` holding the PIC stub assembly blob (created once per process).
///
/// Populated strictly via `sys::write_all` (NEVER mapped `MAP_SHARED | PROT_WRITE`,
/// so `i_mmap_writable == 0` permanently even under concurrent `fork`/`clone` — PR #201)
/// and sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` and
/// re-opened `O_RDONLY | O_CLOEXEC` via [`open_readonly_memfd`] BEFORE any stub maps
/// it `MAP_SHARED | PROT_READ | PROT_EXEC`, clearing `VM_MAYWRITE` on all Linux kernels
/// (including < 6.13 where `MAP_SHARED` on an `O_RDWR` `F_SEAL_WRITE` memfd returns `-EPERM`).
pub(super) fn stub_code_memfd() -> Result<&'static OwnedFd, PlatformError> {
    static CODE_FD: OnceLock<OwnedFd> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    if let Some(fd) = CODE_FD.get() {
        return Ok(fd);
    }
    let _guard = INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(fd) = CODE_FD.get() {
        return Ok(fd);
    }

    let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
    let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
    let len = end.checked_sub(start).ok_or(PlatformError::Backend(0))?;
    // Require strict room for trailing 4-byte `udf #0` (`0x0000_0000`) within STUB_CODE_SIZE.
    assert!(
        len > 0 && len.is_multiple_of(4) && len + 4 <= STUB_CODE_SIZE as usize,
        "arm64 stub code blob ({len} bytes) must be 4B-aligned and fit with trailing udf #0 inside STUB_CODE_SIZE ({STUB_CODE_SIZE})"
    );

    // Fill unused tail with `0x0000_0000` (`udf #0` on AArch64 -> guaranteed SIGILL).
    let mut image = vec![0u8; STUB_CODE_SIZE as usize];
    // SAFETY: `start..end` is immutable `.text` embedded in this binary (`len + 4 <= STUB_CODE_SIZE`).
    unsafe {
        core::ptr::copy_nonoverlapping(start as *const u8, image.as_mut_ptr(), len);
    }

    let fd = create_memfd(
        b"rvisor-arm64-systrap-code\0",
        sys::MFD_CLOEXEC | MFD_ALLOW_SEALING,
        STUB_CODE_SIZE as usize,
    )?;
    sys::write_all(fd.as_raw_fd(), &image).map_err(errno_to_platform_error)?;

    let seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL;
    // SAFETY: `fd` is a live `MFD_ALLOW_SEALING` memfd with zero writable mappings.
    sys::decode_ret(unsafe {
        sys::syscall3(
            sys::SYS_FCNTL,
            fd.as_raw_fd() as isize as usize,
            F_ADD_SEALS,
            seals,
        )
    })
    .map_err(errno_to_platform_error)?;

    // Re-open `O_RDONLY | O_CLOEXEC` before caching so `MAP_SHARED | PROT_READ | PROT_EXEC`
    // in the stub clears `VM_MAYWRITE` without hitting `shmem_mmap`'s `F_SEAL_WRITE` `-EPERM`
    // check on Linux kernels before 6.12/6.13 (issues #581, #597), while keeping both the seals
    // and `!VM_MAYWRITE` (`mprotect(..., PROT_WRITE) == EACCES`) intact.
    let ro_fd = open_readonly_memfd(fd.as_raw_fd())?;
    drop(fd);

    let _ = CODE_FD.set(ro_fd);
    Ok(CODE_FD.get().expect("arm64 stub code memfd initialized"))
}

pub(super) fn stub_section_offsets() -> (u64, u64, u64, u64) {
    let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
    let entry = (&raw const __rvisor_arm64_stub_entry) as usize;
    let mm_start = (&raw const __rvisor_arm64_stub_mm_start) as usize;
    let vcpu_start = (&raw const __rvisor_arm64_stub_vcpu_start) as usize;
    let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
    assert!(entry >= start && mm_start > entry);
    assert!(vcpu_start > mm_start + 4);
    assert!(end > vcpu_start + 4);
    assert!(end - start + 4 <= STUB_CODE_SIZE as usize);
    (
        (entry - start) as u64,
        (mm_start - start) as u64,
        (vcpu_start - start) as u64,
        (end - start) as u64,
    )
}

/// Byte offset from `stub_base` to the instruction immediately following the vCPU
/// command-loop `FUTEX_WAIT` `svc #0` (`__rvisor_arm64_stub_vcpu_futex_ret`).
pub(super) fn stub_vcpu_futex_ret_offset() -> u64 {
    let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
    let vcpu_start = (&raw const __rvisor_arm64_stub_vcpu_start) as usize;
    let futex_ret = (&raw const __rvisor_arm64_stub_vcpu_futex_ret) as usize;
    let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
    assert!(futex_ret > vcpu_start && futex_ret < end);
    (futex_ret - start) as u64
}

/// Build the vCPU-thread classic BPF seccomp program for `[base + vcpu_start_off .. base + vcpu_end_off)`.
///
/// - Requires `arch == AUDIT_ARCH_AARCH64` (else `SECCOMP_RET_KILL_PROCESS`).
/// - Checks exact window `ip_hi == stub_hi && (stub_lo + vcpu_start_off + 4) <= ip_lo < (stub_lo + vcpu_end_off)`
///   (killing TBI0 tagged-PC bypasses such as `0x0100_0000_0040_0000`).
/// - Inside window: allows ONLY `VCPU_ALLOWED_SYSCALLS` plus exact-argument `clone`,
///   `prctl(PR_SET_PDEATHSIG, SIGKILL)` and `seccomp(SECCOMP_SET_MODE_FILTER, 0)`, else
///   `SECCOMP_RET_KILL_PROCESS`.
/// - Outside window (guest `svc #0`, bootstrap code, MM code):
///   - Normal guest `svc #0` (`args[0]_lo != -514 && args[0]_lo != -516`) ->
///     `SECCOMP_RET_TRAP | TRAP_DATA_NORMAL` (fast path).
///   - Sign-extended or zero-extended `-514` (`-ERESTARTNOHAND`) / `-516`
///     (`-ERESTART_RESTARTBLOCK`), i.e. `args[0]_hi in {0, 0xFFFF_FFFF}` ->
///     `SECCOMP_RET_TRAP | TRAP_DATA_{NEG,ZERO}_{514,516}` (decoded from `si_errno`),
///     keeping these common cases on the ~1.4 µs fast path AND beating outer container
///     `SECCOMP_RET_ERRNO` filters.
///   - Non-trivial upper 32 bits (`args[0]_hi != 0 && args[0]_hi != 0xFFFF_FFFF`,
///     such as `0x0000_7EFD_FFFF_FDFC`) -> `SECCOMP_RET_USER_NOTIF (0x7FC0_0000)`.
///
/// # Stacked seccomp filter precedence note
/// Linux `seccomp_run_filters()` selects the minimum action value across all stacked
/// filters (`SECCOMP_RET_TRAP (0x0003_0000) < SECCOMP_RET_ERRNO (0x0005_0000) <
/// SECCOMP_RET_USER_NOTIF (0x7FC0_0000)`). Keeping sign- and zero-extended `-514`/`-516`
/// on `SECCOMP_RET_TRAP | tag` guarantees they always win over outer container
/// `SECCOMP_RET_ERRNO` profiles (Docker default / Kubernetes `RuntimeDefault`); an
/// outer `SECCOMP_RET_ERRNO` filter can preempt the `USER_NOTIF` slow path ONLY on
/// container-blocked syscall numbers with both `args[0]_lo in {-514, -516}` and a
/// non-trivial `args[0]_hi`.
///
/// When `base == 0`, `f[3].k = 0` and `f[5].k` / `f[6].k` store relative offsets
/// patched in child bootstrap (`f[3].k = stub_hi`, `f[5].k += stub_lo`, `f[6].k += stub_lo`).
pub(super) fn build_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    vcpu_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let n = VCPU_ALLOWED_SYSCALLS.len();
    let clone_nr_idx = 8 + n;
    let prctl_nr_idx = clone_nr_idx + 1;
    let seccomp_nr_idx = prctl_nr_idx + 1;
    let clone_chk_idx = seccomp_nr_idx + 1;
    let prctl_chk_idx = clone_chk_idx + 4;
    let seccomp_chk_idx = prctl_chk_idx + 8;
    let kill_idx = seccomp_chk_idx + 8;
    let guest_idx = kill_idx + 1;
    let trap_normal_idx = guest_idx + 3;
    let hi_514_idx = guest_idx + 4;
    let hi_516_idx = guest_idx + 7;
    let notif_idx = guest_idx + 10;
    let trap_neg_514_idx = guest_idx + 11;
    let trap_zero_514_idx = guest_idx + 12;
    let trap_neg_516_idx = guest_idx + 13;
    let trap_zero_516_idx = guest_idx + 14;
    let allow_idx = guest_idx + 15;
    let total = allow_idx + 1;
    assert!(total <= MAX_BPF_INSNS);

    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let ip_lo_start = lo.wrapping_add(vcpu_start_off + 4);
    let ip_lo_end = lo.wrapping_add(vcpu_end_off);

    let mut f = [SockFilter::default(); MAX_BPF_INSNS];
    // 0: A = seccomp_data.arch
    f[0] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARCH,
    };
    // 1: require AUDIT_ARCH_AARCH64 else KILL_PROCESS
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 2) as u8,
        k: AUDIT_ARCH_AARCH64,
    };
    // 2: A = seccomp_data.instruction_pointer (high 32 bits)
    f[2] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_HI,
    };
    // 3: if ip_hi != stub_hi -> guest path (patched by child bootstrap)
    f[3] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (guest_idx - 4) as u8,
        k: hi,
    };
    // 4: A = seccomp_data.instruction_pointer (low 32 bits)
    f[4] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_LO,
    };
    // 5: if ip_lo < stub_lo + vcpu_start_off + 4 -> guest path (patched by child bootstrap)
    f[5] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (guest_idx - 6) as u8,
        k: ip_lo_start,
    };
    // 6: if ip_lo >= stub_lo + vcpu_end_off -> guest path (patched by child bootstrap)
    f[6] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (guest_idx - 7) as u8,
        jf: 0,
        k: ip_lo_end,
    };
    // 7: Inside vCPU runtime window: A = seccomp_data.nr
    f[7] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_NR,
    };
    // 8..8+n: allowlisted vCPU runtime syscalls ONLY
    for (i, &nr) in VCPU_ALLOWED_SYSCALLS.iter().enumerate() {
        let idx = 8 + i;
        f[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (allow_idx - idx - 1) as u8,
            jf: 0,
            k: nr,
        };
    }
    // Spawner-only syscalls (revoked on every vCPU thread by the no-clone filter):
    f[clone_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (clone_chk_idx - clone_nr_idx - 1) as u8,
        jf: 0,
        k: sys::SYS_CLONE as u32,
    };
    f[prctl_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (prctl_chk_idx - prctl_nr_idx - 1) as u8,
        jf: 0,
        k: sys::SYS_PRCTL as u32,
    };
    f[seccomp_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (seccomp_chk_idx - seccomp_nr_idx - 1) as u8,
        jf: (kill_idx - seccomp_nr_idx - 1) as u8,
        k: sys::SYS_SECCOMP as u32,
    };
    // clone: args[0] == CLONE_VCPU_FLAGS exactly.
    let checks: [(usize, u32, u32); 10] = [
        (
            clone_chk_idx,
            SECCOMP_DATA_ARGS0_LO,
            CLONE_VCPU_FLAGS as u32,
        ),
        (clone_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        // prctl: args[0] == PR_SET_PDEATHSIG and args[1] == SIGKILL.
        (
            prctl_chk_idx,
            SECCOMP_DATA_ARGS0_LO,
            sys::PR_SET_PDEATHSIG as u32,
        ),
        (prctl_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        (prctl_chk_idx + 4, SECCOMP_DATA_ARGS1_LO, SIGKILL as u32),
        (prctl_chk_idx + 6, SECCOMP_DATA_ARGS1_HI, 0),
        // seccomp: args[0] == SECCOMP_SET_MODE_FILTER and args[1] (flags) == 0.
        (
            seccomp_chk_idx,
            SECCOMP_DATA_ARGS0_LO,
            SECCOMP_SET_MODE_FILTER as u32,
        ),
        (seccomp_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        (seccomp_chk_idx + 4, SECCOMP_DATA_ARGS1_LO, 0),
        (seccomp_chk_idx + 6, SECCOMP_DATA_ARGS1_HI, 0),
    ];
    for (idx, off, val) in checks {
        f[idx] = SockFilter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: off,
        };
        let last =
            idx == clone_chk_idx + 2 || idx == prctl_chk_idx + 6 || idx == seccomp_chk_idx + 6;
        f[idx + 1] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: if last { (allow_idx - idx - 2) as u8 } else { 0 },
            jf: (kill_idx - idx - 2) as u8,
            k: val,
        };
    }
    // kill_idx: forbidden arch or forbidden syscall inside vCPU window
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    // guest_idx: A = seccomp_data.args[0] low 32 bits
    f[guest_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_LO,
    };
    // guest_idx + 1: if args[0]_lo == -514 (0xFFFF_FDFE) -> inspect args[0]_hi
    f[guest_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (hi_514_idx - (guest_idx + 2)) as u8,
        jf: 0,
        k: (-514i32) as u32,
    };
    // guest_idx + 2: if args[0]_lo == -516 (0xFFFF_FDFC) -> inspect args[0]_hi, else TRAP(0)
    f[guest_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (hi_516_idx - (guest_idx + 3)) as u8,
        jf: 0,
        k: (-516i32) as u32,
    };
    // Hot path returns immediately here: normal guest `svc #0`.
    f[trap_normal_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_NORMAL,
    };
    // hi_514_idx: args[0]_lo == 0xFFFF_FDFE; load args[0]_hi
    f[hi_514_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_HI,
    };
    f[hi_514_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_neg_514_idx - (hi_514_idx + 2)) as u8,
        jf: 0,
        k: 0xFFFF_FFFF,
    };
    f[hi_514_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_zero_514_idx - (hi_514_idx + 3)) as u8,
        jf: (notif_idx - (hi_514_idx + 3)) as u8,
        k: 0,
    };
    // hi_516_idx: args[0]_lo == 0xFFFF_FDFC; load args[0]_hi
    f[hi_516_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_HI,
    };
    f[hi_516_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_neg_516_idx - (hi_516_idx + 2)) as u8,
        jf: 0,
        k: 0xFFFF_FFFF,
    };
    f[hi_516_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_zero_516_idx - (hi_516_idx + 3)) as u8,
        jf: (notif_idx - (hi_516_idx + 3)) as u8,
        k: 0,
    };
    f[notif_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_USER_NOTIF,
    };
    f[trap_neg_514_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_NEG_514,
    };
    f[trap_zero_514_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_ZERO_514,
    };
    f[trap_neg_516_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_NEG_516,
    };
    f[trap_zero_516_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_ZERO_516,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, total as u16)
}

/// Build the dedicated MM-thread classic BPF seccomp program for
/// `[base + mm_start_off .. base + mm_end_off)`.
///
/// The MM thread never executes guest code: ANY wrong architecture, ANY syscall
/// outside `[base + mm_start_off + 4 .. base + mm_end_off)`, or ANY syscall
/// outside `MM_ALLOWED_SYSCALLS` (plus `pwrite64(STUB_REPLY_FD, ..)`) returns
/// `SECCOMP_RET_KILL_PROCESS`.
pub(super) fn build_mm_bpf(
    base: u64,
    mm_start_off: u32,
    mm_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let m = MM_ALLOWED_SYSCALLS.len();
    let pwrite_nr_idx = 8 + m;
    let recvfrom_nr_idx = pwrite_nr_idx + 1;
    let pwrite_chk_idx = recvfrom_nr_idx + 1;
    let recvfrom_chk_idx = pwrite_chk_idx + 2;
    let kill_idx = recvfrom_chk_idx + 12;
    let allow_idx = kill_idx + 1;
    let total = allow_idx + 1;
    assert!(total <= MAX_BPF_INSNS);

    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let ip_lo_start = lo.wrapping_add(mm_start_off + 4);
    let ip_lo_end = lo.wrapping_add(mm_end_off);

    let mut f = [SockFilter::default(); MAX_BPF_INSNS];
    // 0: A = seccomp_data.arch
    f[0] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARCH,
    };
    // 1: require AUDIT_ARCH_AARCH64 else KILL_PROCESS
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 2) as u8,
        k: AUDIT_ARCH_AARCH64,
    };
    // 2: A = seccomp_data.instruction_pointer (high 32 bits)
    f[2] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_HI,
    };
    // 3: if ip_hi != stub_hi -> KILL_PROCESS (patched by child bootstrap)
    f[3] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 4) as u8,
        k: hi,
    };
    // 4: A = seccomp_data.instruction_pointer (low 32 bits)
    f[4] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_LO,
    };
    // 5: if ip_lo < stub_lo + mm_start_off + 4 -> KILL_PROCESS (patched by child bootstrap)
    f[5] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (kill_idx - 6) as u8,
        k: ip_lo_start,
    };
    // 6: if ip_lo >= stub_lo + mm_end_off -> KILL_PROCESS (patched by child bootstrap)
    f[6] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (kill_idx - 7) as u8,
        jf: 0,
        k: ip_lo_end,
    };
    // 7: A = seccomp_data.nr
    f[7] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_NR,
    };
    for (i, &nr) in MM_ALLOWED_SYSCALLS.iter().enumerate() {
        let idx = 8 + i;
        f[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (allow_idx - idx - 1) as u8,
            jf: 0,
            k: nr,
        };
    }
    // Argument-restricted syscalls: `pwrite64(STUB_REPLY_FD, ..)` and lifeline
    // `recvfrom(STUB_SOCK_FD, buf, len, MSG_PEEK|MSG_DONTWAIT, NULL, NULL)`.
    f[pwrite_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (pwrite_chk_idx - pwrite_nr_idx - 1) as u8,
        jf: 0,
        k: sys::SYS_PWRITE64 as u32,
    };
    f[recvfrom_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (recvfrom_chk_idx - recvfrom_nr_idx - 1) as u8,
        jf: (kill_idx - recvfrom_nr_idx - 1) as u8,
        k: sys::SYS_RECVFROM as u32,
    };
    // pwrite64 only on the reply memfd (an fd is an `int`: the kernel ignores the high half).
    f[pwrite_chk_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_LO,
    };
    f[pwrite_chk_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (allow_idx - (pwrite_chk_idx + 2)) as u8,
        jf: (kill_idx - (pwrite_chk_idx + 2)) as u8,
        k: STUB_REPLY_FD as u32,
    };
    // recvfrom only with exact 64-bit arg0 == STUB_SOCK_FD (3), arg3 == MSG_PEEK|MSG_DONTWAIT
    // (0x42), and arg4 == 0 (src_addr == NULL).
    let recvfrom_checks: [(usize, u32, u32); 6] = [
        (recvfrom_chk_idx, SECCOMP_DATA_ARGS0_LO, STUB_SOCK_FD as u32),
        (recvfrom_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        (
            recvfrom_chk_idx + 4,
            SECCOMP_DATA_ARGS3_LO,
            MSG_PEEK_DONTWAIT,
        ),
        (recvfrom_chk_idx + 6, SECCOMP_DATA_ARGS3_HI, 0),
        (recvfrom_chk_idx + 8, SECCOMP_DATA_ARGS4_LO, 0),
        (recvfrom_chk_idx + 10, SECCOMP_DATA_ARGS4_HI, 0),
    ];
    for (idx, off, val) in recvfrom_checks {
        f[idx] = SockFilter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: off,
        };
        let last = idx == recvfrom_chk_idx + 10;
        f[idx + 1] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: if last { (allow_idx - idx - 2) as u8 } else { 0 },
            jf: (kill_idx - idx - 2) as u8,
            k: val,
        };
    }
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, total as u16)
}

/// Build the no-clone filter every spawned vCPU thread stacks on itself: `clone`, `prctl`
/// and `seccomp` inside `[base + vcpu_start_off + 4 .. base + vcpu_end_off)` kill the
/// process; everything else returns `SECCOMP_RET_ALLOW` so the vCPU filter alone decides.
pub(super) fn build_noclone_bpf(
    base: u64,
    vcpu_start_off: u32,
    vcpu_end_off: u32,
) -> ([SockFilter; NOCLONE_BPF_INSNS], u16) {
    let kill_idx = 9;
    let allow_idx = 10;
    let lo = base as u32;
    let mut f = [SockFilter::default(); NOCLONE_BPF_INSNS];
    let ld = |k| SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k,
    };
    f[0] = ld(SECCOMP_DATA_IP_HI);
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (allow_idx - 2) as u8,
        k: (base >> 32) as u32,
    };
    f[2] = ld(SECCOMP_DATA_IP_LO);
    f[3] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (allow_idx - 4) as u8,
        k: lo.wrapping_add(vcpu_start_off + 4),
    };
    f[4] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (allow_idx - 5) as u8,
        jf: 0,
        k: lo.wrapping_add(vcpu_end_off),
    };
    f[5] = ld(SECCOMP_DATA_NR);
    f[6] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (kill_idx - 7) as u8,
        jf: 0,
        k: sys::SYS_CLONE as u32,
    };
    f[7] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (kill_idx - 8) as u8,
        jf: 0,
        k: sys::SYS_PRCTL as u32,
    };
    f[8] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (allow_idx - 9) as u8,
        k: sys::SYS_SECCOMP as u32,
    };
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, (allow_idx + 1) as u16)
}

/// Pre-populate both the vCPU and MM seccomp BPF templates into `shm` before spawning a stub.
pub(super) fn init_seccomp_bpf_templates(shm: *mut ShmControl) {
    let (_, mm_start, vcpu_start, code_end) = stub_section_offsets();
    let (vcpu_filters, vcpu_len) = build_vcpu_bpf(0, vcpu_start as u32, code_end as u32);
    let (mm_filters, mm_len) = build_mm_bpf(0, mm_start as u32, vcpu_start as u32);

    let vcpu_fprog = SockFprog {
        len: vcpu_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    let mm_fprog = SockFprog {
        len: mm_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };

    // SAFETY: `shm` is our writable `ShmControl` mapping, accessed before stub clone.
    unsafe {
        core::ptr::write_volatile(&raw mut (*shm).vcpu_bpf_filters, vcpu_filters);
        core::ptr::write_volatile(&raw mut (*shm).vcpu_bpf_fprog, vcpu_fprog);
        core::ptr::write_volatile(&raw mut (*shm).mm_bpf_filters, mm_filters);
        core::ptr::write_volatile(&raw mut (*shm).mm_bpf_fprog, mm_fprog);
    }
}

pub(super) fn random_probe_start_slot() -> u64 {
    let mut bytes = [0u8; 8];
    if sys::getrandom(&mut bytes, 0).is_ok() {
        u64::from_ne_bytes(bytes) & STUB_BASE_SLOT_MASK
    } else {
        read_cntvct() & STUB_BASE_SLOT_MASK
    }
}

pub(super) fn fallback_max_close_fd() -> u32 {
    let mut rl = RLimit {
        rlim_cur: FALLBACK_MAX_FD_CAP,
        rlim_max: FALLBACK_MAX_FD_CAP,
    };
    // SAFETY: `prlimit64(0, RLIMIT_NOFILE, NULL, &mut rl)` queries current soft fd limit.
    let rc = unsafe {
        sys::syscall4(
            sys::SYS_PRLIMIT64,
            0,
            RLIMIT_NOFILE,
            0,
            (&raw mut rl) as usize,
        )
    };
    if rc == 0 {
        rl.rlim_cur
            .clamp((STUB_REPLY_FD + 3) as u64, FALLBACK_MAX_FD_CAP) as u32
    } else {
        FALLBACK_MAX_FD_CAP as u32
    }
}
