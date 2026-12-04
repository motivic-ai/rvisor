//! Per-vCPU and per-address-space state, KVM register/FP conversions, and `kvm_run` accessors.

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::x86_64::{
    CANONICAL_USER_MAX, FpState, USER_CS, USER_DS, XFEATURE_MASK_FPSSE, eflags,
};
use rvisor_kernel_core::{PlatformError, SpaceId, VcpuId};

use crate::xsave::HostXsave;

use super::super::dirty_ring::VcpuDirtyRing;
use super::super::sys::{EIO, errno_to_platform_error, kvm_ioctl};
use super::super::vm::RunPage;
use super::KvmPlatform;
use super::page_table::{PageTableArena, PtPage};
use super::sys_ram::{
    KERNEL_VA_BASE, SCRATCH_OFF_DS_SEL, SCRATCH_OFF_FS_BASE, SCRATCH_OFF_GS_BASE, USER_RFLAGS_MASK,
    VCPU_SCRATCH_OFFSET, read_u64_le,
};
use super::uapi::{
    KVM_GET_FPU, KVM_GET_MSRS, KVM_GET_REGS, KVM_GET_SREGS, KVM_GET_VCPU_EVENTS, KVM_GET_XSAVE,
    KVM_RUN_OFF_DIRTY_REGS, KVM_RUN_OFF_IO_PORT, KVM_RUN_OFF_SYNC_REGS, KVM_RUN_OFF_SYNC_SREGS,
    KVM_RUN_OFF_VALID_REGS, KVM_SET_FPU, KVM_SET_MSRS, KVM_SET_REGS, KVM_SET_SREGS,
    KVM_SET_VCPU_EVENTS, KVM_SET_XSAVE, KVM_XSAVE_MAX_SIZE, KvmFpu, KvmMsrEntry, KvmMsrs, KvmRegs,
    KvmSregs, KvmVcpuEvents, KvmXsave,
};

// ---------------------------------------------------------------------------
// Per-address-space handles & quiesce guard
// ---------------------------------------------------------------------------

/// Shared lock-free metadata for a guest address space used on `Platform::run`.
pub(super) struct SpaceHandle {
    pub(super) id: SpaceId,
    pub(super) pml4_gpa: u64,
    pub(super) tlb_gen: AtomicU64,
    pub(super) alive: AtomicBool,
    /// Non-zero while an MM operation is performing a live present `2 MiB <-> 4 KiB`
    /// (`PS: 1 <-> 0`) page-size transition. `Platform::run` parks outside `KVM_RUN`
    /// while non-zero so no two vCPUs can simultaneously cache overlapping 2 MiB and
    /// 4 KiB TLB entries (x86-64 TLB multihit / AMD APM Vol. 2 §7.3.3 / Intel SDM Vol. 3A §4.10.2.3).
    pub(super) quiescing: AtomicU32,
}

/// RAII guard that quiesces every vCPU executing in `space` before a present
/// `2 MiB <-> 4 KiB` (`PS: 1 <-> 0`) PDE page-size transition and advances
/// `tlb_gen` before releasing parked vCPUs so every vCPU flushes its TLB before
/// re-entering Ring 3.
pub(super) struct SpaceQuiesceGuard {
    handle: Arc<SpaceHandle>,
}

impl SpaceQuiesceGuard {
    pub(super) fn acquire(kvm: &KvmPlatform, space: SpaceId, handle: &Arc<SpaceHandle>) -> Self {
        handle.quiescing.fetch_add(1, Ordering::SeqCst);
        let guard = Self {
            handle: Arc::clone(handle),
        };
        kvm.shootdown_space(space, u64::MAX);
        guard
    }
}

impl Drop for SpaceQuiesceGuard {
    fn drop(&mut self) {
        // Advance `tlb_gen` BEFORE releasing `quiescing` so every re-entering vCPU
        // sees a strictly newer generation and reloads `CR3` before touching Ring 3.
        self.handle.tlb_gen.fetch_add(1, Ordering::SeqCst);
        self.handle.quiescing.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct AddressSpace {
    pub(super) handle: Arc<SpaceHandle>,
    pub(super) pml4: PtPage,
}

pub(super) struct SpaceTable {
    pub(super) spaces: HashMap<SpaceId, AddressSpace>,
    pub(super) arena: PageTableArena,
    pub(super) next_space_id: u64,
}

// ---------------------------------------------------------------------------
// Per-vCPU state (lock-free notify block + execution mutex)
// ---------------------------------------------------------------------------

pub(super) struct VcpuNotify {
    /// Active `SpaceId.0` while inside `KVM_RUN` (`0` when outside guest mode).
    pub(super) active_space: AtomicU64,
    /// Address-space `tlb_gen` observed by the vCPU prior to entering `KVM_RUN`.
    pub(super) running_tlb_gen: AtomicU64,
    /// Host Linux TID currently executing `KVM_RUN` (`0` when idle).
    pub(super) run_tid: AtomicI32,
    /// Latched cross-thread `Platform::kick` request.
    pub(super) kick_pending: AtomicBool,
    /// Internal TLB shootdown request (does not surface `Exit::Kicked`).
    pub(super) shootdown_pending: AtomicBool,
    /// Set to `true` once `destroy_vcpu` begins draining this vCPU.
    pub(super) destroyed: AtomicBool,
    /// Owned `mmap` of `struct kvm_run`, kept mapped for `Arc<VcpuNotify>`'s full
    /// lifetime so `kick()` / `shootdown_space()` can never use-after-`munmap`.
    pub(super) run: RunPage,
}

impl VcpuNotify {
    #[inline]
    pub(super) fn immediate_exit_atomic(&self) -> &AtomicU8 {
        self.run.immediate_exit()
    }
}

pub(super) struct VcpuExecState {
    /// True iff hardware RIP currently sits at `LSTAR_SYSRET_VA` (`sysretq`) in Ring 0.
    pub(super) at_sysret_stub: bool,
    /// True iff hardware CS is Ring 0 after an IDT exception exit (so `iretq` returns
    /// directly to Ring 3 without `KVM_SYNC_X86_SREGS` when `CR3` and segments match).
    pub(super) at_ring0_exc: bool,
    /// True iff hardware `CS/SS/DS/ES` are already configured for Ring 3.
    pub(super) sregs_ring3_synced: bool,
    /// True whenever the vCPU may have run since `MSR_KERNEL_GS_BASE` was last known to hold `vcpu_scratch_va`.
    pub(super) kernel_gs_base_unsettled: bool,
    pub(super) cached_space: Option<Arc<SpaceHandle>>,
    pub(super) loaded_space: Option<SpaceId>,
    pub(super) loaded_tlb_gen: u64,
    /// Cached hardware `ds`/`es`/`fs`/`gs` selectors and `fs`/`gs` bases, refreshed on every exit.
    pub(super) loaded_fs_base: u64,
    pub(super) loaded_gs_base: u64,
    pub(super) loaded_ds_sel: u16,
    pub(super) loaded_es_sel: u16,
    pub(super) loaded_fs_sel: u16,
    pub(super) loaded_gs_sel: u16,
    pub(super) base_sregs: KvmSregs,
}

pub(super) struct Vcpu {
    pub(super) fd: OwnedFd,
    pub(super) sys_page_idx: usize,
    pub(super) xcr0: u64,
    pub(super) notify: Arc<VcpuNotify>,
    pub(super) dirty_ring: Option<VcpuDirtyRing>,
    pub(super) exec: Mutex<VcpuExecState>,
}

// SAFETY: `Vcpu` synchronizes non-atomic `kvm_run` access through `exec` mutex
// (only `immediate_exit` is touched atomically across threads via `VcpuNotify`,
// which owns the `kvm_run` mapping until the last `Arc<VcpuNotify>` drops).
unsafe impl Send for Vcpu {}
unsafe impl Sync for Vcpu {}

impl Vcpu {
    #[inline]
    fn kvm_run_base(&self) -> usize {
        self.notify.run.base()
    }

    #[inline]
    pub(super) fn exit_reason(&self) -> u32 {
        self.notify.run.exit_reason()
    }

    #[inline]
    pub(super) fn io_port(&self) -> u16 {
        // SAFETY: `kvm_run_base` holds a valid `struct kvm_run` with `exit_reason == KVM_EXIT_IO`.
        unsafe {
            core::ptr::read_volatile((self.kvm_run_base() + KVM_RUN_OFF_IO_PORT) as *const u16)
        }
    }

    /// Write `kvm_run.kvm_valid_regs`.
    ///
    /// # Safety
    /// Caller must hold `self.exec` and have verified `has_sync_regs` (so the `kvm_run`
    /// mapping is at least `KVM_RUN_MIN_SYNC_MMAP_SIZE` bytes).
    #[inline]
    pub(super) unsafe fn set_valid_regs(&self, bits: u64) {
        // SAFETY: Guaranteed by caller contract.
        unsafe {
            core::ptr::write_volatile(
                (self.kvm_run_base() + KVM_RUN_OFF_VALID_REGS) as *mut u64,
                bits,
            );
        }
    }

    /// Read `kvm_run.kvm_dirty_regs`.
    ///
    /// # Safety
    /// Caller must hold `self.exec` and have verified `has_sync_regs` (so the `kvm_run`
    /// mapping is at least `KVM_RUN_MIN_SYNC_MMAP_SIZE` bytes).
    #[inline]
    pub(super) unsafe fn dirty_regs(&self) -> u64 {
        // SAFETY: Guaranteed by caller contract.
        unsafe {
            core::ptr::read_volatile((self.kvm_run_base() + KVM_RUN_OFF_DIRTY_REGS) as *const u64)
        }
    }

    /// Write `kvm_run.kvm_dirty_regs`.
    ///
    /// # Safety
    /// Caller must hold `self.exec` and have verified `has_sync_regs` (so the `kvm_run`
    /// mapping is at least `KVM_RUN_MIN_SYNC_MMAP_SIZE` bytes).
    #[inline]
    pub(super) unsafe fn set_dirty_regs(&self, bits: u64) {
        // SAFETY: Guaranteed by caller contract.
        unsafe {
            core::ptr::write_volatile(
                (self.kvm_run_base() + KVM_RUN_OFF_DIRTY_REGS) as *mut u64,
                bits,
            );
        }
    }

    /// Read `kvm_run.s.regs.regs`.
    ///
    /// # Safety
    /// Caller must hold `self.exec`, have verified `has_sync_regs` (so the `kvm_run`
    /// mapping is at least `KVM_RUN_MIN_SYNC_MMAP_SIZE` bytes), and ensure `KVM_RUN`
    /// populated `s.regs.regs`.
    #[inline]
    pub(super) unsafe fn read_sync_regs(&self) -> KvmRegs {
        // SAFETY: Guaranteed by caller contract.
        unsafe { core::ptr::read((self.kvm_run_base() + KVM_RUN_OFF_SYNC_REGS) as *const KvmRegs) }
    }

    /// Write `kvm_run.s.regs.regs`.
    ///
    /// # Safety
    /// Caller must hold `self.exec` and have verified `has_sync_regs` (so the `kvm_run`
    /// mapping is at least `KVM_RUN_MIN_SYNC_MMAP_SIZE` bytes).
    #[inline]
    pub(super) unsafe fn write_sync_regs(&self, regs: &KvmRegs) {
        // SAFETY: Guaranteed by caller contract.
        unsafe {
            core::ptr::write(
                (self.kvm_run_base() + KVM_RUN_OFF_SYNC_REGS) as *mut KvmRegs,
                *regs,
            );
        }
    }

    /// Write `kvm_run.s.regs.sregs`.
    ///
    /// # Safety
    /// Caller must hold `self.exec` and have verified `has_sync_regs` (so the `kvm_run`
    /// mapping is at least `KVM_RUN_MIN_SYNC_MMAP_SIZE` bytes).
    #[inline]
    pub(super) unsafe fn write_sync_sregs(&self, sregs: &KvmSregs) {
        // SAFETY: Guaranteed by caller contract.
        unsafe {
            core::ptr::write(
                (self.kvm_run_base() + KVM_RUN_OFF_SYNC_SREGS) as *mut KvmSregs,
                *sregs,
            );
        }
    }

    pub(super) fn ioctl_get_regs(&self) -> Result<KvmRegs, PlatformError> {
        let mut regs = KvmRegs::default();
        kvm_ioctl(self.fd.as_raw_fd(), KVM_GET_REGS, (&raw mut regs) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(regs)
    }

    pub(super) fn ioctl_set_regs(&self, regs: &KvmRegs) -> Result<(), PlatformError> {
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_SET_REGS,
            (regs as *const KvmRegs) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    /// Drop any event KVM still holds queued for re-injection (a signal interrupted its
    /// delivery) and return the hardware exception among them as `(vector, error_code)`.
    /// Left queued, it would be delivered after `run` rewrites `regs`/`sregs`.
    /// Relies on `KVM_CAP_EXCEPTION_PAYLOAD` staying disabled: KVM then writes a
    /// pending `#PF` address into `cr2` before returning, so `cr2` is valid here.
    pub(super) fn take_queued_exception(&self) -> Result<Option<(u8, u64)>, PlatformError> {
        let mut ev = KvmVcpuEvents::default();
        let fd = self.fd.as_raw_fd();
        kvm_ioctl(fd, KVM_GET_VCPU_EVENTS, (&raw mut ev) as c_long)
            .map_err(errno_to_platform_error)?;
        let queued = (ev.exception_injected | ev.exception_pending) != 0;
        ev.exception_injected = 0;
        ev.exception_pending = 0;
        kvm_ioctl(fd, KVM_SET_VCPU_EVENTS, (&raw const ev) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(queued.then_some((ev.exception_nr, u64::from(ev.exception_error_code))))
    }

    pub(super) fn ioctl_get_sregs(&self) -> Result<KvmSregs, PlatformError> {
        let mut sregs = KvmSregs::default();
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_GET_SREGS,
            (&raw mut sregs) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(sregs)
    }

    pub(super) fn ioctl_set_sregs(&self, sregs: &KvmSregs) -> Result<(), PlatformError> {
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_SET_SREGS,
            (sregs as *const KvmSregs) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    pub(super) fn ioctl_get_msr(&self, index: u32) -> Result<u64, PlatformError> {
        let mut msrs = KvmMsrs {
            nmsrs: 1,
            pad: 0,
            entries: [KvmMsrEntry {
                index,
                reserved: 0,
                data: 0,
            }],
        };
        let n = kvm_ioctl(self.fd.as_raw_fd(), KVM_GET_MSRS, (&raw mut msrs) as c_long)
            .map_err(errno_to_platform_error)?;
        if n != 1 {
            return Err(PlatformError::Backend(EIO));
        }
        Ok(msrs.entries[0].data)
    }

    pub(super) fn ioctl_set_msr(&self, index: u32, data: u64) -> Result<(), PlatformError> {
        let msrs = KvmMsrs {
            nmsrs: 1,
            pad: 0,
            entries: [KvmMsrEntry {
                index,
                reserved: 0,
                data,
            }],
        };
        let n = kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_SET_MSRS,
            (&raw const msrs) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        if n != 1 {
            return Err(PlatformError::Backend(EIO));
        }
        Ok(())
    }
}

pub(super) struct VcpuTable {
    pub(super) vcpus: HashMap<VcpuId, Arc<Vcpu>>,
    pub(super) free_sys_pages: Vec<usize>,
    pub(super) next_sys_page: usize,
    pub(super) next_vcpu_id: u32,
    pub(super) next_kvm_vcpu_idx: u32,
}

// ---------------------------------------------------------------------------
// Register & FP state conversions
// ---------------------------------------------------------------------------

#[inline]
pub(super) const fn is_canonical_addr(addr: u64) -> bool {
    addr < CANONICAL_USER_MAX || addr >= KERNEL_VA_BASE
}

#[inline]
pub(super) const fn sanitize_user_rflags(rflags: u64) -> u64 {
    (rflags & USER_RFLAGS_MASK) | eflags::FIXED | eflags::IF
}

#[inline]
pub(super) const fn exception_has_error_code(vec: u8) -> bool {
    matches!(vec, 8 | 10 | 11 | 12 | 13 | 14 | 17)
}

#[inline]
pub(super) fn user_regs_to_kvm_regs(regs: &Regs, rip: u64, rflags: u64) -> KvmRegs {
    KvmRegs {
        rax: regs.rax,
        rbx: regs.rbx,
        rcx: regs.rcx,
        rdx: regs.rdx,
        rsi: regs.rsi,
        rdi: regs.rdi,
        rsp: regs.rsp,
        rbp: regs.rbp,
        r8: regs.r8,
        r9: regs.r9,
        r10: regs.r10,
        r11: regs.r11,
        r12: regs.r12,
        r13: regs.r13,
        r14: regs.r14,
        r15: regs.r15,
        rip,
        rflags,
    }
}

#[inline]
pub(super) fn copy_gprs_from_kvm(regs: &mut Regs, kvm: &KvmRegs) {
    regs.rax = kvm.rax;
    regs.rbx = kvm.rbx;
    regs.rcx = kvm.rcx;
    regs.rdx = kvm.rdx;
    regs.rsi = kvm.rsi;
    regs.rdi = kvm.rdi;
    regs.rsp = kvm.rsp;
    regs.rbp = kvm.rbp;
    regs.r8 = kvm.r8;
    regs.r9 = kvm.r9;
    regs.r10 = kvm.r10;
    regs.r11 = kvm.r11;
    regs.r12 = kvm.r12;
    regs.r13 = kvm.r13;
    regs.r14 = kvm.r14;
    regs.r15 = kvm.r15;
}

#[inline]
pub(super) fn sync_segments_from_sregs(exec: &mut VcpuExecState, sregs: &KvmSregs) {
    exec.loaded_fs_base = sregs.fs.base;
    exec.loaded_gs_base = sregs.gs.base;
    exec.loaded_ds_sel = sregs.ds.selector;
    exec.loaded_es_sel = sregs.es.selector;
    exec.loaded_fs_sel = sregs.fs.selector;
    exec.loaded_gs_sel = sregs.gs.selector;
}

#[inline]
pub(super) fn sync_segments_from_scratch(exec: &mut VcpuExecState, page_host: usize) {
    // SAFETY: `page_host` is this vCPU's dedicated 4 KiB Slot-0 page and the caller holds
    // `vcpu.exec`, so no guest execution or other thread accesses the scratch area.
    let sels = unsafe {
        exec.loaded_fs_base = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_FS_BASE);
        exec.loaded_gs_base = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_GS_BASE);
        read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_DS_SEL)
    };
    exec.loaded_ds_sel = sels as u16;
    exec.loaded_es_sel = (sels >> 16) as u16;
    exec.loaded_fs_sel = (sels >> 32) as u16;
    exec.loaded_gs_sel = (sels >> 48) as u16;
}

#[inline]
pub(super) fn copy_segments_from_exec(regs: &mut Regs, exec: &VcpuExecState) {
    regs.fs_base = exec.loaded_fs_base;
    regs.gs_base = exec.loaded_gs_base;
    regs.ds = exec.loaded_ds_sel as u64;
    regs.es = exec.loaded_es_sel as u64;
    regs.fs = exec.loaded_fs_sel as u64;
    regs.gs = exec.loaded_gs_sel as u64;
}

#[inline]
pub(super) fn populate_syscall_regs(regs: &mut Regs, kvm: &KvmRegs, exec: &VcpuExecState) {
    copy_gprs_from_kvm(regs, kvm);
    regs.orig_rax = kvm.rax;
    regs.rip = kvm.rcx;
    regs.eflags = kvm.r11;
    regs.cs = USER_CS;
    regs.ss = USER_DS;
    copy_segments_from_exec(regs, exec);
}

fn fp_state_to_kvm_fpu(fp: &FpState) -> KvmFpu {
    let mut fpu = KvmFpu {
        fcw: fp.fcw,
        fsw: fp.fsw,
        ftwx: fp.ftw as u8,
        pad1: 0,
        last_opcode: fp.fop,
        last_ip: fp.rip,
        last_dp: fp.rdp,
        mxcsr: fp.mxcsr,
        pad2: 0,
        fpr: [[0; 16]; 8],
        xmm: [[0; 16]; 16],
    };
    for (i, reg) in fp.st_space.iter().enumerate() {
        fpu.fpr[i][0..8].copy_from_slice(&reg[0].to_le_bytes());
        fpu.fpr[i][8..16].copy_from_slice(&reg[1].to_le_bytes());
    }
    for (i, reg) in fp.xmm_space.iter().enumerate() {
        fpu.xmm[i][0..8].copy_from_slice(&reg[0].to_le_bytes());
        fpu.xmm[i][8..16].copy_from_slice(&reg[1].to_le_bytes());
    }
    fpu
}

fn kvm_fpu_to_fp_state(fpu: &KvmFpu) -> FpState {
    let mut fp = FpState {
        fcw: fpu.fcw,
        fsw: fpu.fsw,
        ftw: fpu.ftwx as u16,
        fop: fpu.last_opcode,
        rip: fpu.last_ip,
        rdp: fpu.last_dp,
        mxcsr: fpu.mxcsr,
        mxcsr_mask: FpState::DEFAULT_MXCSR_MASK,
        st_space: [[0; 2]; 8],
        xmm_space: [[0; 2]; 16],
        _reserved: [0; 12],
        sw_reserved: [0; 12],
    };
    for (i, bytes) in fpu.fpr.iter().enumerate() {
        fp.st_space[i][0] = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        fp.st_space[i][1] = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    }
    for (i, bytes) in fpu.xmm.iter().enumerate() {
        fp.xmm_space[i][0] = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        fp.xmm_space[i][1] = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    }
    fp
}

pub(super) fn write_fp_bytes_to_vcpu(
    vcpu_fd: RawFd,
    has_xsave: bool,
    xsave: &HostXsave,
    guest_xcr0: u64,
    data: &[u8],
) -> Result<(), PlatformError> {
    if data.len() < xsave.size {
        return Err(PlatformError::InvalidArgument);
    }
    if has_xsave {
        let mut k = KvmXsave::default();
        // SAFETY: `KvmXsave.region` is 4096 bytes (`KVM_XSAVE_MAX_SIZE >= xsave.size`).
        let region = unsafe {
            core::slice::from_raw_parts_mut(k.region.as_mut_ptr().cast::<u8>(), KVM_XSAVE_MAX_SIZE)
        };
        xsave.filter(data, guest_xcr0, &mut region[..xsave.size]);
        if !xsave.has_header() {
            // `xsave` is FXSAVE-only (512 bytes) while KVM exposes `KVM_SET_XSAVE`:
            // set `xstate_bv = XFEATURE_MASK_FPSSE` so `XRSTOR` loads x87 and SSE.
            k.region[128] = XFEATURE_MASK_FPSSE as u32;
            k.region[129] = 0;
        }
        kvm_ioctl(vcpu_fd, KVM_SET_XSAVE, (&raw const k) as c_long)
            .map_err(errno_to_platform_error)?;
    } else {
        let mut clean = [0u8; FpState::FXSAVE_SIZE];
        xsave.filter(data, XFEATURE_MASK_FPSSE, &mut clean);
        let fp = FpState::from_le_bytes(&clean);
        let fpu = fp_state_to_kvm_fpu(&fp);
        kvm_ioctl(vcpu_fd, KVM_SET_FPU, (&raw const fpu) as c_long)
            .map_err(errno_to_platform_error)?;
    }
    Ok(())
}

pub(super) fn read_fp_bytes_from_vcpu(
    vcpu_fd: RawFd,
    has_xsave: bool,
    xsave: &HostXsave,
    guest_xcr0: u64,
    out: &mut [u8],
) -> Result<(), PlatformError> {
    if out.len() < xsave.size {
        return Err(PlatformError::InvalidArgument);
    }
    if has_xsave {
        let mut k = KvmXsave::default();
        kvm_ioctl(vcpu_fd, KVM_GET_XSAVE, (&raw mut k) as c_long)
            .map_err(errno_to_platform_error)?;
        // SAFETY: `KvmXsave.region` is 4096 bytes (`KVM_XSAVE_MAX_SIZE >= xsave.size`).
        let region = unsafe {
            core::slice::from_raw_parts(k.region.as_ptr().cast::<u8>(), KVM_XSAVE_MAX_SIZE)
        };
        xsave.filter(&region[..xsave.size], guest_xcr0, &mut out[..xsave.size]);
    } else {
        let mut fpu = KvmFpu::default();
        kvm_ioctl(vcpu_fd, KVM_GET_FPU, (&raw mut fpu) as c_long)
            .map_err(errno_to_platform_error)?;
        let fp = kvm_fpu_to_fp_state(&fpu);
        xsave.filter(
            &fp.to_le_bytes(),
            XFEATURE_MASK_FPSSE,
            &mut out[..xsave.size],
        );
    }
    Ok(())
}
