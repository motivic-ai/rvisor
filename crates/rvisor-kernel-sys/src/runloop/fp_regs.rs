use rvisor_kernel_arch::arm64::{
    FpState as Arm64FpState, Regs as Arm64Regs,
    syscall::{SYS_CLONE as SYS_CLONE_ARM64, SYS_CLONE3 as SYS_CLONE3_ARM64},
};
use rvisor_kernel_arch::x86_64::{
    FpState as X86_64FpState, Regs as X86_64Regs,
    syscall::{
        SYS_CLONE as SYS_CLONE_X86_64, SYS_CLONE3 as SYS_CLONE3_X86_64,
        SYS_FORK as SYS_FORK_X86_64, SYS_VFORK as SYS_VFORK_X86_64,
    },
    xsave_image,
};
use rvisor_kernel_arch::{ArchKind, Regs as PlatformRegs, SignalFrameLayout};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{Platform, PlatformError, VcpuId};
use rvisor_kernel_table::PrivateOwner;
use rvisor_kernel_task::{FpExtState, TaskTables};

use crate::arch_regs::{load_x86_64_fp_state, load_x86_64_general_regs, store_x86_64_fp_state};

use super::RunLoopHooks;

#[inline]
pub(super) fn set_syscall_return(
    arch: ArchKind,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    val: u64,
) {
    match arch {
        ArchKind::Arm64 | ArchKind::X86_64 => {
            // `x[0]` stores `x0` on arm64 and `rax` on x86-64.
            tasks.general_regs_mut(owner).x[0] = val;
        }
    }
}

#[inline]
pub(super) fn notify_signal_delivered_hooks<H: RunLoopHooks>(
    hooks: &mut H,
    guest_arch: ArchKind,
    tasks: &TaskTables,
    owner: &PrivateOwner<Task>,
    signo: i32,
    layout: &SignalFrameLayout,
) {
    let compat_regs = tasks.general_regs(owner).to_arch();
    hooks.on_signal_delivered(signo, layout, &compat_regs);
    if guest_arch == ArchKind::X86_64 {
        let x86_regs = load_x86_64_general_regs(tasks, owner);
        hooks.on_x86_64_signal_delivered(signo, layout, &x86_regs);
    }
}

#[inline]
pub(super) fn is_spawn_syscall(arch: ArchKind, nr: u64) -> bool {
    match arch {
        ArchKind::Arm64 => nr == SYS_CLONE_ARM64 || nr == SYS_CLONE3_ARM64,
        ArchKind::X86_64 => {
            nr == SYS_CLONE_X86_64
                || nr == SYS_CLONE3_X86_64
                || nr == SYS_FORK_X86_64
                || nr == SYS_VFORK_X86_64
        }
    }
}

/// Pull live FP/SIMD state from `vcpu` into `TaskFpState` (and `FpExtState` on
/// x86-64 XSAVE platforms) using the platform's architecture-native layout.
#[inline]
pub(crate) fn sync_fp_from_platform(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
) -> Result<(), PlatformError> {
    fetch_fp_from_platform(platform, vcpu, tasks, owner).map(drop)
}

/// [`sync_fp_from_platform`], also returning the platform's whole image when it holds
/// more than `TaskFpState` does (x86-64 XSAVE: `TaskFpState` gets the FXSAVE part).
/// Signal delivery saves it in the guest's frame; a park hands it back on resume.
#[inline]
pub(super) fn fetch_fp_from_platform(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
) -> Result<Option<Vec<u8>>, PlatformError> {
    let caps = platform.caps();
    match caps.arch {
        ArchKind::Arm64 => {
            if caps.fp_state.size as usize == Arm64FpState::SIZE {
                let mut buf = [0u8; Arm64FpState::SIZE];
                platform.get_fp_state(vcpu, &mut buf)?;
                tasks.store_fp_state(owner, Arm64FpState::from_le_bytes(&buf));
            }
        }
        ArchKind::X86_64 => {
            let sz = caps.fp_state.size as usize;
            if sz == X86_64FpState::FXSAVE_SIZE {
                let mut buf = [0u8; X86_64FpState::FXSAVE_SIZE];
                platform.get_fp_state(vcpu, &mut buf)?;
                store_x86_64_fp_state(tasks, owner, X86_64FpState::from_le_bytes(&buf));
                tasks.clear_fp_ext_state(owner);
            } else if sz >= X86_64FpState::FXSAVE_SIZE + rvisor_kernel_task::MIN_FP_EXT_TAIL_BYTES
                && caps.fp_state.feature_mask != 0
            {
                let mut buf = vec![0u8; sz];
                platform.get_fp_state(vcpu, &mut buf)?;
                let fx: [u8; X86_64FpState::FXSAVE_SIZE] =
                    buf[..X86_64FpState::FXSAVE_SIZE].try_into().unwrap();
                store_x86_64_fp_state(tasks, owner, X86_64FpState::from_le_bytes(&fx));
                tasks.set_fp_ext_state(
                    owner,
                    Some(FpExtState {
                        feature_mask: caps.fp_state.feature_mask,
                        tail: buf[X86_64FpState::FXSAVE_SIZE..].to_vec(),
                    }),
                );
                return Ok(Some(buf));
            }
        }
    }
    Ok(None)
}

/// Push `TaskFpState` onto `vcpu` using the platform's architecture-native
/// layout (528-byte arm64 FPSIMD or 512-byte x86-64 FXSAVE).
///
/// On an x86-64 XSAVE layout the components `TaskFpState` cannot hold come from
/// `x86_64_xstate` (an image of the platform's layout), and are initialised when it is
/// `None`: start-up, handler entry, `execve`.
#[inline]
pub(super) fn sync_fp_to_platform(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    owner: &PrivateOwner<Task>,
    x86_64_xstate: Option<&[u8]>,
) -> Result<(), PlatformError> {
    let caps = platform.caps();
    match caps.arch {
        ArchKind::Arm64 => {
            if caps.fp_state.size as usize == Arm64FpState::SIZE {
                let fp = tasks.fp_state(owner).to_arch();
                platform.set_fp_state(vcpu, &fp.to_le_bytes())?;
            }
        }
        ArchKind::X86_64 => {
            let sz = caps.fp_state.size as usize;
            let fp = load_x86_64_fp_state(tasks, owner);
            if sz == X86_64FpState::FXSAVE_SIZE {
                platform.set_fp_state(vcpu, &fp.to_le_bytes())?;
            } else if sz >= X86_64FpState::FXSAVE_SIZE + rvisor_kernel_task::MIN_FP_EXT_TAIL_BYTES
                && caps.fp_state.feature_mask != 0
            {
                if let Some(ext) = x86_64_xstate {
                    platform.set_fp_state(vcpu, &xsave_image(&fp, Some(ext), sz))?;
                } else if let Some(ext) = tasks.fp_ext_state(owner) {
                    let mut full = vec![0u8; X86_64FpState::FXSAVE_SIZE + ext.tail.len()];
                    full[X86_64FpState::FXSAVE_SIZE..].copy_from_slice(&ext.tail);
                    platform.set_fp_state(vcpu, &xsave_image(&fp, Some(&full), sz))?;
                } else {
                    platform.set_fp_state(vcpu, &xsave_image(&fp, None, sz))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(super) fn arm64_to_platform_regs(regs: Arm64Regs) -> PlatformRegs {
    regs
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(super) fn apply_platform_to_arm64_regs(dst: &mut Arm64Regs, src: &PlatformRegs) {
    *dst = *src;
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(super) fn x86_64_to_platform_regs(regs: X86_64Regs) -> PlatformRegs {
    crate::arch_regs::x86_64_to_task_general_regs(regs).to_arch()
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(super) fn platform_to_x86_64_regs(src: &PlatformRegs) -> X86_64Regs {
    let g = rvisor_kernel_task::TaskGeneralRegs::from_arch(*src);
    crate::arch_regs::task_general_regs_to_x86_64(&g)
}

/// On x86-64 hosts, `Platform::run` exchanges `x86_64::UserRegs` (`ActiveArch::Regs`)
/// while portable arm64 mock platforms store arm64 `TaskGeneralRegs`. Project the
/// syscall / control registers cleanly across the boundary so portable arm64 mock
/// platforms run identically on x86-64 hosts.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn arm64_to_platform_regs(regs: Arm64Regs) -> PlatformRegs {
    PlatformRegs {
        rdi: regs.pt.x[0],
        rsi: regs.pt.x[1],
        rdx: regs.pt.x[2],
        r10: regs.pt.x[3],
        r8: regs.pt.x[4],
        r9: regs.pt.x[5],
        rax: regs.pt.x[0],
        orig_rax: regs.pt.x[8],
        rbp: regs.pt.x[29],
        r15: regs.pt.x[30],
        rip: regs.pt.pc,
        rsp: regs.pt.sp,
        eflags: regs.pt.pstate,
        fs_base: regs.tpidr_el0,
        gs_base: regs.orig_x0,
        ..PlatformRegs::default()
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn apply_platform_to_arm64_regs(dst: &mut Arm64Regs, src: &PlatformRegs) {
    dst.pt.x[0] = src.rdi;
    dst.pt.x[1] = src.rsi;
    dst.pt.x[2] = src.rdx;
    dst.pt.x[3] = src.r10;
    dst.pt.x[4] = src.r8;
    dst.pt.x[5] = src.r9;
    dst.pt.x[8] = src.orig_rax;
    dst.pt.x[29] = src.rbp;
    dst.pt.x[30] = src.r15;
    dst.pt.pc = src.rip;
    dst.pt.sp = src.rsp;
    dst.pt.pstate = src.eflags;
    dst.tpidr_el0 = src.fs_base;
    dst.orig_x0 = src.gs_base;
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn x86_64_to_platform_regs(regs: X86_64Regs) -> PlatformRegs {
    regs
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn platform_to_x86_64_regs(src: &PlatformRegs) -> X86_64Regs {
    *src
}
