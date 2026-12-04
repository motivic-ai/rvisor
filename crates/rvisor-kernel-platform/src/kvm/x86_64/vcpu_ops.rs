//! vCPU execution loop (`Platform::run`) and synchronous/asynchronous exit classification.

use core::ffi::c_long;
use core::sync::atomic::Ordering;
use std::os::fd::AsRawFd;
use std::sync::Arc;

use rvisor_kernel_abi::signal::{BUS_ADRALN, SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGTRAP};
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::x86_64::{CANONICAL_USER_MAX, PAGE_SIZE, USER_CS, USER_DS, eflags};
use rvisor_kernel_core::{Access, Exit, PlatformError, SignalInfo, SpaceId, VcpuId};

use super::super::sys::{
    EAGAIN, EFAULT, EINTR, EIO, KVM_EXIT_DIRTY_RING_FULL, KVM_EXIT_FAIL_ENTRY, KVM_EXIT_HLT,
    KVM_EXIT_INTERNAL_ERROR, KVM_EXIT_INTR, KVM_EXIT_IO, KVM_EXIT_MMIO, KVM_EXIT_SHUTDOWN, KVM_RUN,
    errno_to_platform_error, last_errno, syscall,
};
use super::KvmPlatform;
use super::sys_ram::{
    IDT_STUB_BASE_VA, IDT_STUB_STRIDE, KERNEL_CS_SEL, KERNEL_VA_BASE, LSTAR_CLOBBER_START,
    LSTAR_OUT_OFF, LSTAR_SWAPGS_ENTER_END, LSTAR_SWAPGS_EXIT_OFF, LSTAR_SYSRET_VA, LSTAR_VA,
    MSR_KERNEL_GS_BASE, NUM_EXC_VECTORS, PAGE_SIZE_USIZE, PORT_EXC_BASE, PORT_SYSCALL,
    SCRATCH_OFF_RAX, SCRATCH_OFF_RCX, SCRATCH_OFF_RDX, SYS_IOCTL, TLB_FLUSH_POP_RAX_OFF,
    TLB_FLUSH_STUB_LEN, TLB_FLUSH_STUB_VA, VCPU_SCRATCH_OFFSET, current_tid, kernel_cs_segment,
    kernel_ds_segment, read_u64_le, user_data_segment, vcpu_scratch_va, write_u64_le,
};
use super::uapi::{KVM_SYNC_X86_REGS, KVM_SYNC_X86_SREGS, KvmRegs, KvmSregs};
use super::vcpu::{
    Vcpu, VcpuExecState, copy_gprs_from_kvm, copy_segments_from_exec, exception_has_error_code,
    is_canonical_addr, populate_syscall_regs, sanitize_user_rflags, sync_segments_from_scratch,
    sync_segments_from_sregs, user_regs_to_kvm_regs,
};

// Signal `si_code` values (`uapi/asm-generic/siginfo.h`).
const ILL_ILLOPC: i32 = 1;
const FPE_INTDIV: i32 = 1;
const FPE_FLTINV: i32 = 7;
pub(super) const TRAP_TRACE: i32 = 2;

impl KvmPlatform {
    /// Decode an IDT exception frame pushed onto `vcpu`'s Ring-0 stack in Slot 0.
    fn decode_exception(
        &self,
        vcpu: &Vcpu,
        exec: &mut VcpuExecState,
        vec: u8,
        kvm_regs: &KvmRegs,
        kvm_sregs: &KvmSregs,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
        let has_err = exception_has_error_code(vec);

        // SAFETY: `page_host` is this vCPU's dedicated 4 KiB Slot-0 page and we hold `vcpu.exec`,
        // so the top of the Ring-0 exception stack (`[PAGE_SIZE_USIZE - 48 .. PAGE_SIZE_USIZE)`)
        // is mapped and exclusively owned by this thread.
        let (user_ss, user_rsp, user_rflags, user_cs, user_rip, err_code) = unsafe {
            let user_ss = read_u64_le(page_host, PAGE_SIZE_USIZE - 8);
            let user_rsp = read_u64_le(page_host, PAGE_SIZE_USIZE - 16);
            let user_rflags = read_u64_le(page_host, PAGE_SIZE_USIZE - 24);
            let user_cs = read_u64_le(page_host, PAGE_SIZE_USIZE - 32);
            let user_rip = read_u64_le(page_host, PAGE_SIZE_USIZE - 40);
            let err_code = if has_err {
                read_u64_le(page_host, PAGE_SIZE_USIZE - 48)
            } else {
                0
            };
            (user_ss, user_rsp, user_rflags, user_cs, user_rip, err_code)
        };

        copy_gprs_from_kvm(regs, kvm_regs);
        regs.rip = user_rip;
        regs.rsp = user_rsp;
        regs.eflags = user_rflags;
        regs.cs = user_cs;
        regs.ss = user_ss;
        regs.orig_rax = u64::MAX;
        copy_segments_from_exec(regs, exec);
        let res = self.exception_exit(exec, vec, err_code, kvm_sregs, regs);
        if res.is_ok() {
            exec.at_ring0_exc = self.has_sync_regs
                && kvm_sregs.cs.selector == KERNEL_CS_SEL
                && kvm_sregs.cs.dpl == 0;
        }
        res
    }

    /// Map exception `vec` raised by the Ring-3 instruction at `regs.rip` to its `Exit`.
    fn exception_exit(
        &self,
        exec: &mut VcpuExecState,
        vec: u8,
        err_code: u64,
        kvm_sregs: &KvmSregs,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let user_rip = regs.rip;
        exec.at_sysret_stub = false;
        exec.at_ring0_exc = false;
        exec.sregs_ring3_synced = false;

        match vec {
            // `#PF`: exact hardware error code bit 4 = instruction fetch, bit 1 = write, else read.
            14 => {
                let access = if (err_code & 0x10) != 0 {
                    Access::EXEC
                } else if (err_code & 0x02) != 0 {
                    Access::WRITE
                } else {
                    Access::READ
                };
                Ok(Exit::Fault {
                    addr: kvm_sregs.cr2,
                    access,
                })
            }
            // `#UD`: invalid opcode.
            6 => Ok(Exit::Signal(SignalInfo {
                signo: SIGILL,
                code: ILL_ILLOPC,
                addr: user_rip,
            })),
            // `#BP` (`int3`): software breakpoint trap.
            3 => Ok(Exit::Signal(SignalInfo {
                signo: SIGTRAP,
                code: SI_KERNEL,
                addr: 0,
            })),
            // `#DB`: debug / single-step trap (`TRAP_TRACE = 2`).
            1 => Ok(Exit::Signal(SignalInfo {
                signo: SIGTRAP,
                code: TRAP_TRACE,
                addr: user_rip,
            })),
            // `#DE`: integer divide error.
            0 => Ok(Exit::Signal(SignalInfo {
                signo: SIGFPE,
                code: FPE_INTDIV,
                addr: user_rip,
            })),
            // `#NM` / `#MF` / `#XF`: floating-point / SIMD exception.
            7 | 16 | 19 => Ok(Exit::Signal(SignalInfo {
                signo: SIGFPE,
                code: FPE_FLTINV,
                addr: user_rip,
            })),
            // `#SS`: stack-segment fault -> Linux delivers `SIGBUS`.
            12 => Ok(Exit::Signal(SignalInfo {
                signo: SIGBUS,
                code: SI_KERNEL,
                addr: 0,
            })),
            // `#AC`: alignment check.
            17 => Ok(Exit::Signal(SignalInfo {
                signo: SIGBUS,
                code: BUS_ADRALN,
                addr: user_rip,
            })),
            // `#GP` (13) and any other protection/segment trap.
            _ => Ok(Exit::Signal(SignalInfo {
                signo: SIGSEGV,
                code: SI_KERNEL,
                addr: 0,
            })),
        }
    }

    /// Classify an asynchronous exit (`-EINTR` / `KVM_EXIT_INTR`) after KVM
    /// actually entered `kvm_arch_vcpu_ioctl_run`.
    ///
    /// Returns `Ok(Some(exit))` if `Platform::run` should return immediately,
    /// or `Ok(None)` to retry `KVM_RUN` (e.g. TLB shootdown or spurious signal).
    pub(super) fn handle_async_exit(
        &self,
        vcpu: &Vcpu,
        exec: &mut VcpuExecState,
        regs: &mut Regs,
    ) -> Result<Option<Exit>, PlatformError> {
        let res = self.classify_async_exit(vcpu, exec, regs);
        if res.is_ok() {
            exec.kernel_gs_base_unsettled = false;
        }
        res
    }

    fn classify_async_exit(
        &self,
        vcpu: &Vcpu,
        exec: &mut VcpuExecState,
        regs: &mut Regs,
    ) -> Result<Option<Exit>, PlatformError> {
        let kvm_regs = vcpu.ioctl_get_regs()?;
        #[cfg(test)]
        self.last_async_rip.store(kvm_regs.rip, Ordering::Relaxed);
        let kvm_sregs = vcpu.ioctl_get_sregs()?;
        sync_segments_from_sregs(exec, &kvm_sregs);

        // Check whether the async interruption caught the vCPU inside our
        // Ring-0 stub space (`>= KERNEL_VA_BASE`).
        if kvm_regs.rip >= LSTAR_VA && kvm_regs.rip <= LSTAR_VA + LSTAR_OUT_OFF {
            #[cfg(test)]
            self.lstar_async_exits.fetch_add(1, Ordering::Relaxed);
            // Guest completed `syscall` and entered Ring 0, before `out 0x80, al` exited.
            // Leave `kick_pending` latched (if set) so the caller handles this syscall
            // first and observes `Exit::Kicked` on the next `run`.
            let mut guest_regs = kvm_regs;
            let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
            let off = kvm_regs.rip - LSTAR_VA;
            if (LSTAR_SWAPGS_ENTER_END..=LSTAR_SWAPGS_EXIT_OFF).contains(&off) {
                let guest_gs_base = vcpu.ioctl_get_msr(MSR_KERNEL_GS_BASE)?;
                vcpu.ioctl_set_msr(MSR_KERNEL_GS_BASE, vcpu_scratch_va(vcpu.sys_page_idx))?;
                exec.loaded_gs_base = guest_gs_base;
            }
            if (LSTAR_CLOBBER_START..=LSTAR_SWAPGS_EXIT_OFF).contains(&off) {
                // SAFETY: `page_host` is this vCPU's dedicated 4 KiB Slot-0 page and we hold
                // `vcpu.exec`, so scratch offsets `0x200..0x218` are mapped and exclusively owned.
                unsafe {
                    guest_regs.rax = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_RAX);
                    guest_regs.rcx = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_RCX);
                    guest_regs.rdx = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_RDX);
                }
            }
            exec.at_sysret_stub = false;
            exec.at_ring0_exc = false;
            exec.sregs_ring3_synced = false;
            populate_syscall_regs(regs, &guest_regs, exec);
            return Ok(Some(Exit::Syscall));
        }

        if kvm_regs.rip == LSTAR_SYSRET_VA {
            // Interrupted right before `sysretq` returned to Ring 3. Logical user
            // state is still in `rcx` (rip) and `r11` (eflags), while `rax` holds
            // the post-syscall return value — do NOT clobber `orig_rax` with it.
            exec.at_sysret_stub = true;
            exec.at_ring0_exc = false;
            exec.sregs_ring3_synced = false;
            copy_gprs_from_kvm(regs, &kvm_regs);
            regs.orig_rax = u64::MAX;
            regs.rip = kvm_regs.rcx;
            regs.eflags = kvm_regs.r11;
            regs.cs = USER_CS;
            regs.ss = USER_DS;
            copy_segments_from_exec(regs, exec);
            if vcpu.notify.kick_pending.swap(false, Ordering::AcqRel) {
                return Ok(Some(Exit::Kicked));
            }
            return Ok(None);
        }

        if kvm_regs.rip >= TLB_FLUSH_STUB_VA
            && kvm_regs.rip < TLB_FLUSH_STUB_VA + TLB_FLUSH_STUB_LEN
        {
            // Interrupted mid-flight inside `mov rax, cr3; mov cr3, rax; pop rax; iretq`.
            // Recover exact Ring-3 register state from the `iretq` frame we wrote on
            // this vCPU's Ring-0 stack in Slot 0.
            let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
            copy_gprs_from_kvm(regs, &kvm_regs);
            // SAFETY: `page_host` is this vCPU's dedicated 4 KiB Slot-0 page and we hold
            // `vcpu.exec`, so `[PAGE_SIZE_USIZE - 48 .. PAGE_SIZE_USIZE)` is mapped and exclusive.
            unsafe {
                if kvm_regs.rip <= TLB_FLUSH_STUB_VA + TLB_FLUSH_POP_RAX_OFF {
                    regs.rax = read_u64_le(page_host, PAGE_SIZE_USIZE - 48);
                }
                regs.rip = read_u64_le(page_host, PAGE_SIZE_USIZE - 40);
                regs.cs = read_u64_le(page_host, PAGE_SIZE_USIZE - 32);
                regs.eflags = read_u64_le(page_host, PAGE_SIZE_USIZE - 24);
                regs.rsp = read_u64_le(page_host, PAGE_SIZE_USIZE - 16);
                regs.ss = read_u64_le(page_host, PAGE_SIZE_USIZE - 8);
            }
            regs.orig_rax = u64::MAX;
            copy_segments_from_exec(regs, exec);
            exec.at_sysret_stub = false;
            exec.at_ring0_exc = false;
            exec.sregs_ring3_synced = false;
            // Force a fresh TLB flush on re-entry in case `mov cr3, rax` had not executed yet.
            exec.loaded_tlb_gen = 0;
            if vcpu.notify.kick_pending.swap(false, Ordering::AcqRel) {
                return Ok(Some(Exit::Kicked));
            }
            return Ok(None);
        }

        if kvm_regs.rip >= IDT_STUB_BASE_VA
            && kvm_regs.rip < IDT_STUB_BASE_VA + (NUM_EXC_VECTORS as u64) * IDT_STUB_STRIDE
        {
            let vec = ((kvm_regs.rip - IDT_STUB_BASE_VA) / IDT_STUB_STRIDE) as u8;
            let exit = self.decode_exception(vcpu, exec, vec, &kvm_regs, &kvm_sregs, regs)?;
            return Ok(Some(exit));
        }

        // Normal Ring-3 interruption.
        copy_gprs_from_kvm(regs, &kvm_regs);
        regs.rip = kvm_regs.rip;
        regs.eflags = kvm_regs.rflags;
        regs.cs = USER_CS;
        regs.ss = USER_DS;
        regs.orig_rax = u64::MAX;
        copy_segments_from_exec(regs, exec);
        exec.at_sysret_stub = false;
        exec.at_ring0_exc = false;

        if let Some((vec, err_code)) = vcpu.take_queued_exception()? {
            return self
                .exception_exit(exec, vec, err_code, &kvm_sregs, regs)
                .map(Some);
        }

        // The vCPU exited from Ring 3 with no queued exception, so KVM's Ring-3
        // `sregs` (`CS/SS/CR3/FS/GS`) remain valid for the next `run()` (which
        // still re-checks `need_tlb_flush` and `sregs_unchanged`). Keep `false`
        // on the `!has_sync_regs` fallback path.
        exec.sregs_ring3_synced = self.has_sync_regs && kvm_regs.rip < KERNEL_VA_BASE;

        if vcpu.notify.kick_pending.swap(false, Ordering::AcqRel) {
            return Ok(Some(Exit::Kicked));
        }
        Ok(None)
    }

    pub(super) fn run_impl(
        &self,
        vcpu_id: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let mut exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }

        // Lock-free fast space handle cache hit when running in the same live space.
        let space_handle = match &exec.cached_space {
            Some(h) if h.id == space && h.alive.load(Ordering::Acquire) => Arc::clone(h),
            _ => {
                let h = self.lookup_space_handle(space)?;
                exec.cached_space = Some(Arc::clone(&h));
                h
            }
        };

        // Pre-validate canonicality so VMENTRY never fails with `KVM_EXIT_FAIL_ENTRY`.
        if !is_canonical_addr(regs.fs_base) || !is_canonical_addr(regs.gs_base) {
            return Err(PlatformError::InvalidArgument);
        }

        let tid = current_tid();

        'outer: loop {
            if vcpu.notify.destroyed.load(Ordering::Acquire) {
                return Err(PlatformError::InvalidArgument);
            }

            // 1. Honor any pre-latched kick before touching hardware state.
            if vcpu.notify.kick_pending.swap(false, Ordering::AcqRel) {
                return Ok(Exit::Kicked);
            }
            vcpu.notify
                .shootdown_pending
                .store(false, Ordering::Release);

            // Re-verify space liveness in case a concurrent destroy raced.
            if !space_handle.alive.load(Ordering::Acquire) {
                exec.cached_space = None;
                exec.loaded_space = None;
                exec.loaded_tlb_gen = 0;
                exec.sregs_ring3_synced = false;
                exec.at_sysret_stub = false;
                exec.at_ring0_exc = false;
                return Err(PlatformError::InvalidArgument);
            }

            // Park outside `KVM_RUN` while a concurrent `2 MiB <-> 4 KiB` (`PS: 1 <-> 0`)
            // page-size transition is in progress (`SpaceQuiesceGuard`).
            if space_handle.quiescing.load(Ordering::Acquire) != 0 {
                let mut qspins = 0u32;
                while space_handle.quiescing.load(Ordering::Acquire) != 0 {
                    if vcpu.notify.destroyed.load(Ordering::Acquire)
                        || !space_handle.alive.load(Ordering::Acquire)
                        || vcpu.notify.kick_pending.load(Ordering::Acquire)
                    {
                        break;
                    }
                    qspins = qspins.saturating_add(1);
                    if qspins < 16 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(50));
                    }
                }
                continue;
            }

            // Non-canonical `rip` cannot enter hardware Ring 3 -> deliver Linux SIGSEGV.
            if !is_canonical_addr(regs.rip) {
                regs.orig_rax = u64::MAX;
                exec.at_sysret_stub = false;
                exec.at_ring0_exc = false;
                exec.sregs_ring3_synced = false;
                return Ok(Exit::Signal(SignalInfo {
                    signo: SIGSEGV,
                    code: SI_KERNEL,
                    addr: 0,
                }));
            }

            // High-canonical supervisor addresses (`>= KERNEL_VA_BASE`, `PML4[256..512]`)
            // are strictly inaccessible from Ring 3 (`U/S = 0` or non-present). Surfacing
            // `#PF(EXEC)` directly here also prevents KVM's `complete_fast_pio_out` from
            // advancing `rip` by +2 if an untrusted caller sets `regs.rip == LSTAR_VA + LSTAR_OUT_OFF`
            // (matching `vcpu->arch.pio.linear_rip`) immediately after `KVM_EXIT_IO`.
            if regs.rip >= KERNEL_VA_BASE {
                regs.orig_rax = u64::MAX;
                regs.cs = USER_CS;
                regs.ss = USER_DS;
                exec.at_sysret_stub = false;
                exec.at_ring0_exc = false;
                exec.sregs_ring3_synced = false;
                return Ok(Exit::Fault {
                    addr: regs.rip,
                    access: Access::EXEC,
                });
            }

            if exec.kernel_gs_base_unsettled {
                vcpu.ioctl_set_msr(MSR_KERNEL_GS_BASE, vcpu_scratch_va(vcpu.sys_page_idx))?;
                exec.kernel_gs_base_unsettled = false;
            }

            let cur_gen = space_handle.tlb_gen.load(Ordering::Acquire);
            let user_rflags = sanitize_user_rflags(regs.eflags);
            let ds_seg = user_data_segment(regs.ds, 0);
            let es_seg = user_data_segment(regs.es, 0);
            let fs_seg = user_data_segment(regs.fs, regs.fs_base);
            let gs_seg = user_data_segment(regs.gs, regs.gs_base);
            let ds_sel = ds_seg.selector;
            let es_sel = es_seg.selector;
            let fs_sel = fs_seg.selector;
            let gs_sel = gs_seg.selector;

            let need_tlb_flush = exec.loaded_space != Some(space) || exec.loaded_tlb_gen != cur_gen;

            let segments_unchanged = exec.loaded_space == Some(space)
                && exec.loaded_fs_base == fs_seg.base
                && exec.loaded_gs_base == gs_seg.base
                && exec.loaded_ds_sel == ds_sel
                && exec.loaded_es_sel == es_sel
                && exec.loaded_fs_sel == fs_sel
                && exec.loaded_gs_sel == gs_sel;

            let sregs_unchanged = !need_tlb_flush && segments_unchanged;

            // 2. Fast-path syscall resume via `sysretq` (zero `KVM_SET_SREGS` ioctl!):
            //    Safe whenever vCPU is parked at `LSTAR_SYSRET_VA` (`sysretq`), `sregs`
            //    are unchanged, `rip` is strictly canonical user space, and the
            //    caller did not independently modify `rip`/`rcx`/`eflags`/`r11` or set `TF`/`RF`.
            let use_sysret_fast_path = exec.at_sysret_stub
                && sregs_unchanged
                && regs.rip < CANONICAL_USER_MAX
                && regs.rcx == regs.rip
                && regs.r11 == user_rflags
                && (user_rflags & (eflags::TF | eflags::RF)) == 0;

            // 2b. Fast-path Ring-0 `iretq` resume (zero `KVM_SYNC_X86_SREGS`!):
            //     When the vCPU is already in Ring 0 (`at_ring0_exc` after `#PF`/exception, or
            //     `at_sysret_stub` when `sysretq` is ineligible or `need_tlb_flush` is set) and
            //     `CR3` + user data/TLS segments are unchanged, jump directly to `pop rax; iretq`
            //     (or `mov rax, cr3; mov cr3, rax; pop rax; iretq` when flushing TLB).
            let use_iret_fast_path = !use_sysret_fast_path
                && (exec.at_ring0_exc || exec.at_sysret_stub)
                && segments_unchanged
                && regs.rip < CANONICAL_USER_MAX
                && is_canonical_addr(regs.rsp);

            let need_sregs_sync = !use_sysret_fast_path
                && !use_iret_fast_path
                && (need_tlb_flush || !exec.sregs_ring3_synced || !sregs_unchanged);

            let entry_kvm_regs = if use_sysret_fast_path {
                // Keep Ring-0 `rflags = FIXED (0x2)` for the single `sysretq`;
                // `sysretq` loads Ring-3 `RIP = RCX` and `RFLAGS = R11`.
                let mut kr = user_regs_to_kvm_regs(regs, LSTAR_SYSRET_VA, eflags::FIXED);
                kr.rcx = regs.rip;
                kr.r11 = user_rflags;
                kr
            } else if use_iret_fast_path || need_tlb_flush {
                // Ring-0 `iretq` return (with architectural `mov rax, cr3; mov cr3, rax` prefix
                // when `need_tlb_flush` is set, or direct `pop rax; iretq` otherwise).
                let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
                let rsp0_va = KERNEL_VA_BASE + ((vcpu.sys_page_idx as u64) + 1) * PAGE_SIZE;
                // SAFETY: `page_host` is this vCPU's dedicated 4 KiB Slot-0 page and we hold
                // `vcpu.exec`, so `[PAGE_SIZE_USIZE - 48 .. PAGE_SIZE_USIZE)` is writable and exclusive.
                unsafe {
                    write_u64_le(page_host, PAGE_SIZE_USIZE - 8, USER_DS);
                    write_u64_le(page_host, PAGE_SIZE_USIZE - 16, regs.rsp);
                    write_u64_le(page_host, PAGE_SIZE_USIZE - 24, user_rflags);
                    write_u64_le(page_host, PAGE_SIZE_USIZE - 32, USER_CS);
                    write_u64_le(page_host, PAGE_SIZE_USIZE - 40, regs.rip);
                    write_u64_le(page_host, PAGE_SIZE_USIZE - 48, regs.rax);
                }
                let stub_va = if need_tlb_flush {
                    TLB_FLUSH_STUB_VA
                } else {
                    TLB_FLUSH_STUB_VA + TLB_FLUSH_POP_RAX_OFF
                };
                let mut kr = user_regs_to_kvm_regs(regs, stub_va, eflags::FIXED);
                kr.rsp = rsp0_va - 48;
                kr
            } else {
                user_regs_to_kvm_regs(regs, regs.rip, user_rflags)
            };

            let mut entry_sregs = exec.base_sregs;
            if need_sregs_sync {
                exec.base_sregs.cr3 = space_handle.pml4_gpa;
                exec.base_sregs.ds = ds_seg;
                exec.base_sregs.es = es_seg;
                exec.base_sregs.fs = fs_seg;
                exec.base_sregs.gs = gs_seg;
                entry_sregs = exec.base_sregs;
                if need_tlb_flush {
                    entry_sregs.cs = kernel_cs_segment();
                    entry_sregs.ss = kernel_ds_segment();
                }
            }

            if self.has_sync_regs {
                // SAFETY: `self.has_sync_regs` guarantees `kvm_run` is sized for sync_regs
                // and we hold `vcpu.exec`.
                unsafe {
                    vcpu.write_sync_regs(&entry_kvm_regs);
                    let mut dirty = KVM_SYNC_X86_REGS;
                    if need_sregs_sync {
                        vcpu.write_sync_sregs(&entry_sregs);
                        dirty |= KVM_SYNC_X86_SREGS;
                    }
                    vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                    vcpu.set_dirty_regs(dirty);
                }
            } else {
                // In the `!has_sync_regs` fallback path, NEVER mark `sregs_ring3_synced = true`
                // (especially when `need_tlb_flush` loads Ring-0 segments!) and do NOT commit
                // `loaded_space`/`loaded_tlb_gen` until `KVM_RUN` actually executes. Any error
                // or pre-`KVM_RUN` Dekker abort leaves cached state invalidated so the next
                // `run()` reloads segments and flushes TLB cleanly.
                if need_sregs_sync {
                    exec.at_sysret_stub = false;
                    exec.at_ring0_exc = false;
                    exec.sregs_ring3_synced = false;
                    exec.loaded_space = None;
                    exec.loaded_tlb_gen = 0;
                    vcpu.ioctl_set_sregs(&entry_sregs)?;
                }
                if let Err(e) = vcpu.ioctl_set_regs(&entry_kvm_regs) {
                    exec.at_sysret_stub = false;
                    exec.at_ring0_exc = false;
                    exec.sregs_ring3_synced = false;
                    exec.loaded_space = None;
                    exec.loaded_tlb_gen = 0;
                    return Err(e);
                }
            }

            // 3. Publish active-in-guest state for cross-thread `kick` and TLB shootdown,
            //    re-entering `KVM_RUN` in place on `KVM_EXIT_DIRTY_RING_FULL` without
            //    clobbering live guest registers.
            let mut resuming_dirty_ring = false;
            loop {
                vcpu.notify.running_tlb_gen.store(cur_gen, Ordering::SeqCst);
                vcpu.notify.active_space.store(space.0, Ordering::SeqCst);
                vcpu.notify.run_tid.store(tid, Ordering::SeqCst);
                vcpu.notify
                    .immediate_exit_atomic()
                    .store(0, Ordering::SeqCst);

                // Re-check kick, shootdown, vCPU/space liveness, and TLB generation AFTER
                // clearing `immediate_exit` to close every Dekker interleaving window cleanly.
                let space_dead = !space_handle.alive.load(Ordering::SeqCst);
                let vcpu_dead = vcpu.notify.destroyed.load(Ordering::SeqCst);
                if space_dead
                    || vcpu_dead
                    || vcpu.notify.kick_pending.load(Ordering::SeqCst)
                    || vcpu.notify.shootdown_pending.load(Ordering::SeqCst)
                    || space_handle.quiescing.load(Ordering::SeqCst) != 0
                    || space_handle.tlb_gen.load(Ordering::SeqCst) != cur_gen
                {
                    vcpu.notify.run_tid.store(0, Ordering::SeqCst);
                    vcpu.notify.active_space.store(0, Ordering::SeqCst);
                    if self.has_sync_regs {
                        // SAFETY: `self.has_sync_regs` is verified and we hold `vcpu.exec`.
                        unsafe {
                            vcpu.set_dirty_regs(0);
                        }
                    } else if !resuming_dirty_ring {
                        exec.at_sysret_stub = false;
                        exec.at_ring0_exc = false;
                        exec.sregs_ring3_synced = false;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                    }
                    if space_dead || vcpu_dead {
                        exec.cached_space = None;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                        exec.sregs_ring3_synced = false;
                        exec.at_sysret_stub = false;
                        exec.at_ring0_exc = false;
                        return Err(PlatformError::InvalidArgument);
                    }
                    if resuming_dirty_ring {
                        match self.handle_async_exit(&vcpu, &mut exec, regs) {
                            Ok(Some(exit)) => return Ok(exit),
                            Ok(None) => continue 'outer,
                            Err(e) => {
                                exec.at_sysret_stub = false;
                                exec.at_ring0_exc = false;
                                exec.sregs_ring3_synced = false;
                                exec.loaded_space = None;
                                exec.loaded_tlb_gen = 0;
                                return Err(e);
                            }
                        }
                    }
                    continue 'outer;
                }

                // 4. Enter KVM guest execution!
                exec.kernel_gs_base_unsettled = true;
                // SAFETY: `vcpu.fd` is a valid KVM vCPU fd and `exec` mutex serializes access.
                let rc = unsafe {
                    syscall(
                        SYS_IOCTL,
                        vcpu.fd.as_raw_fd() as c_long,
                        KVM_RUN,
                        0 as c_long,
                    )
                };

                // Immediately unpublish in-guest state so any waiting shootdown proceeds.
                vcpu.notify.run_tid.store(0, Ordering::SeqCst);
                vcpu.notify.active_space.store(0, Ordering::SeqCst);

                if rc < 0 {
                    let err = last_errno();
                    if err == EINTR || err == EAGAIN {
                        // If `immediate_exit` aborted `KVM_RUN` before KVM ran `sync_regs`,
                        // `kvm_dirty_regs` is still non-zero and the guest never executed.
                        // SAFETY: `self.has_sync_regs` is verified and we hold `vcpu.exec`.
                        if !resuming_dirty_ring
                            && self.has_sync_regs
                            && unsafe { vcpu.dirty_regs() } != 0
                        {
                            exec.kernel_gs_base_unsettled = false;
                            // SAFETY: `self.has_sync_regs` is verified and we hold `vcpu.exec`.
                            unsafe {
                                vcpu.set_dirty_regs(0);
                            }
                            if vcpu.notify.kick_pending.swap(false, Ordering::AcqRel) {
                                return Ok(Exit::Kicked);
                            }
                            continue 'outer;
                        }
                        if !resuming_dirty_ring {
                            if need_sregs_sync {
                                exec.loaded_space = Some(space);
                                exec.loaded_tlb_gen = cur_gen;
                                exec.loaded_fs_base = fs_seg.base;
                                exec.loaded_gs_base = gs_seg.base;
                                exec.loaded_ds_sel = ds_sel;
                                exec.loaded_es_sel = es_sel;
                                exec.loaded_fs_sel = fs_sel;
                                exec.loaded_gs_sel = gs_sel;
                            } else if use_iret_fast_path && need_tlb_flush {
                                exec.loaded_tlb_gen = cur_gen;
                            }
                        }
                        match self.handle_async_exit(&vcpu, &mut exec, regs) {
                            Ok(Some(exit)) => return Ok(exit),
                            Ok(None) => continue 'outer,
                            Err(e) => {
                                exec.at_sysret_stub = false;
                                exec.at_ring0_exc = false;
                                exec.sregs_ring3_synced = false;
                                exec.loaded_space = None;
                                exec.loaded_tlb_gen = 0;
                                return Err(e);
                            }
                        }
                    }
                    exec.at_sysret_stub = false;
                    exec.at_ring0_exc = false;
                    exec.sregs_ring3_synced = false;
                    exec.loaded_space = None;
                    exec.loaded_tlb_gen = 0;
                    return Err(errno_to_platform_error(err));
                }

                // KVM executed `sync_regs` and ran the guest. Commit `sregs` cache state.
                if !resuming_dirty_ring {
                    if need_sregs_sync {
                        exec.loaded_space = Some(space);
                        exec.loaded_tlb_gen = cur_gen;
                        exec.loaded_fs_base = fs_seg.base;
                        exec.loaded_gs_base = gs_seg.base;
                        exec.loaded_ds_sel = ds_sel;
                        exec.loaded_es_sel = es_sel;
                        exec.loaded_fs_sel = fs_sel;
                        exec.loaded_gs_sel = gs_sel;
                    } else if use_iret_fast_path && need_tlb_flush {
                        exec.loaded_tlb_gen = cur_gen;
                    }
                }

                let exit_reason = vcpu.exit_reason();
                match exit_reason {
                    KVM_EXIT_IO => {
                        let port = vcpu.io_port();
                        let kvm_regs = if self.has_sync_regs {
                            // SAFETY: `self.has_sync_regs` is verified, we hold `vcpu.exec`,
                            // and `KVM_RUN` just populated `s.regs.regs`.
                            unsafe { vcpu.read_sync_regs() }
                        } else {
                            match vcpu.ioctl_get_regs() {
                                Ok(r) => r,
                                Err(e) => {
                                    exec.at_sysret_stub = false;
                                    exec.at_ring0_exc = false;
                                    exec.sregs_ring3_synced = false;
                                    exec.loaded_space = None;
                                    exec.loaded_tlb_gen = 0;
                                    return Err(e);
                                }
                            }
                        };

                        if port == PORT_SYSCALL {
                            #[cfg(test)]
                            self.last_async_rip.store(0, Ordering::Relaxed);
                            let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
                            sync_segments_from_scratch(&mut exec, page_host);
                            exec.at_sysret_stub = true;
                            exec.at_ring0_exc = false;
                            exec.sregs_ring3_synced = false;
                            exec.kernel_gs_base_unsettled = false;
                            populate_syscall_regs(regs, &kvm_regs, &exec);
                            return Ok(Exit::Syscall);
                        }

                        if (PORT_EXC_BASE..PORT_EXC_BASE + NUM_EXC_VECTORS as u16).contains(&port) {
                            let kvm_sregs = match vcpu.ioctl_get_sregs() {
                                Ok(s) => s,
                                Err(e) => {
                                    exec.at_sysret_stub = false;
                                    exec.at_ring0_exc = false;
                                    exec.sregs_ring3_synced = false;
                                    exec.loaded_space = None;
                                    exec.loaded_tlb_gen = 0;
                                    return Err(e);
                                }
                            };
                            sync_segments_from_sregs(&mut exec, &kvm_sregs);
                            exec.kernel_gs_base_unsettled = false;
                            let vec = (port - PORT_EXC_BASE) as u8;
                            return self.decode_exception(
                                &vcpu, &mut exec, vec, &kvm_regs, &kvm_sregs, regs,
                            );
                        }

                        exec.at_sysret_stub = false;
                        exec.at_ring0_exc = false;
                        exec.sregs_ring3_synced = false;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                        return Err(PlatformError::Backend(EIO));
                    }
                    KVM_EXIT_DIRTY_RING_FULL => {
                        // Drain this vCPU's dirty ring into the VM-wide pending buffer,
                        // reset dirty rings in KVM, and transparently continue `KVM_RUN`
                        // without touching live guest register state.
                        if let Err(err) = self.drain_vcpu_dirty_ring(&vcpu, true) {
                            exec.at_sysret_stub = false;
                            exec.at_ring0_exc = false;
                            exec.sregs_ring3_synced = false;
                            exec.loaded_space = None;
                            exec.loaded_tlb_gen = 0;
                            return Err(err);
                        }
                        resuming_dirty_ring = true;
                        if self.has_sync_regs {
                            // SAFETY: `self.has_sync_regs` is verified and we hold `vcpu.exec`.
                            unsafe {
                                vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                                vcpu.set_dirty_regs(0);
                            }
                        }
                        continue;
                    }
                    KVM_EXIT_INTR => match self.handle_async_exit(&vcpu, &mut exec, regs) {
                        Ok(Some(exit)) => return Ok(exit),
                        Ok(None) => continue 'outer,
                        Err(e) => {
                            exec.at_sysret_stub = false;
                            exec.at_ring0_exc = false;
                            exec.sregs_ring3_synced = false;
                            exec.loaded_space = None;
                            exec.loaded_tlb_gen = 0;
                            return Err(e);
                        }
                    },
                    KVM_EXIT_MMIO => {
                        exec.at_sysret_stub = false;
                        exec.at_ring0_exc = false;
                        exec.sregs_ring3_synced = false;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                        return Err(PlatformError::Backend(EFAULT));
                    }
                    KVM_EXIT_HLT
                    | KVM_EXIT_SHUTDOWN
                    | KVM_EXIT_FAIL_ENTRY
                    | KVM_EXIT_INTERNAL_ERROR => {
                        exec.at_sysret_stub = false;
                        exec.at_ring0_exc = false;
                        exec.sregs_ring3_synced = false;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                        return Err(PlatformError::Backend(EIO));
                    }
                    _ => {
                        exec.at_sysret_stub = false;
                        exec.at_ring0_exc = false;
                        exec.sregs_ring3_synced = false;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                        return Err(PlatformError::Backend(EIO));
                    }
                }
            }
        }
    }
}
