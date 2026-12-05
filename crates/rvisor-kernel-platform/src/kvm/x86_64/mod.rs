//! Linux x86-64 `KvmPlatform` backend (K1: warden on host).
//!
//! Architecture summary:
//! - Guest executes in 64-bit Long Mode Ring 3 (`USER_CS = 0x33`, `USER_DS = 0x2b`,
//!   `IOPL = 0`).
//! - Every guest `syscall` enters a supervisor-only Ring-0 `MSR_LSTAR` stub that
//!   snapshots `ds`/`es`/`fs`/`gs` and `fs`/`gs` bases into per-vCPU Slot-0 scratch,
//!   restores its scratch GPRs, and exits via `out 0x80, al` (`KVM_EXIT_IO`) before
//!   `sysretq`. On steady-state syscall return (when `space`, TLB generation,
//!   segment selectors/bases, and canonical `rip`/`rflags` are unchanged),
//!   the host resumes at `sysretq` using `KVM_SYNC_X86_REGS` alone — one `KVM_RUN`
//!   ioctl per syscall trap and zero `KVM_SET_SREGS` ioctls.
//! - Every synchronous guest exception (`#PF`, `#UD`, `#BP`, `#DB`, `#DE`, `#GP`,
//!   `#AC`, `#MF`, `#XF`, ...) vectors through the supervisor-only IDT to a
//!   per-vector 2-byte `out (0x90 + vec), al` stub on a per-vCPU Ring-0 stack
//!   (`TSS.RSP0`). The host reads the hardware interrupt frame directly from
//!   slot 0 host memory and surfaces exact `Exit::Fault { addr, access }` or
//!   `Exit::Signal(SignalInfo)`.
//! - Memory slots are few and large (Hazard `B:F8.2`):
//!   - Slot 0 (`GPA 0x0000_0000`, 2 MiB): shared IDT, Ring-0 trap stubs, and
//!     per-vCPU GDT + 64-bit TSS + Ring-0 stack pages.
//!   - Page-table arena slots (`GPA 0x0020_0000..0x4000_0000`, growable 16 MiB
//!     slabs): 4-level x86-64 guest page tables (`PML4 -> PDPT -> PD -> PT`).
//!   - Guest backing slots (`GPA >= 0x1_0000_0000`): one whole-region KVM memslot
//!     per distinct shareable [`RegionId`] backed by a `KvmPlatform`-owned `mmap`
//!     from [`BackingRegistry`], with a reverse map for native dirty tracking
//!     (`KVM_MEM_LOG_DIRTY_PAGES` with per-vCPU `KVM_CAP_DIRTY_LOG_RING` by default
//!     and `KVM_GET_DIRTY_LOG` fallback).
//! - FP/XSAVE & CPUID consistency: `caps().fp_state` advertises the host+KVM
//!   standard-format XSAVE layout intersected with `FPSSE | YMM | AVX-512` (within
//!   `KvmXsave`'s 4096-byte buffer), falling back to 512-byte
//!   [`rvisor_kernel_arch::x86_64::FXSAVE_FP_LAYOUT`] when KVM lacks
//!   `KVM_CAP_XSAVE` or `KVM_CAP_XCRS`. Guest CPUID and `XCR0` match the advertised
//!   vector features (always stripping `FSGSBASE`, `MPX`, `PKU`/`OSPKE`, `AMX`,
//!   `AVX10`, and `APX`), and `get_fp_state`/`set_fp_state` transfer the full XSAVE
//!   image filtered to each vCPU's `XCR0`.
//! - Segment readback: `FSGSBASE` is hidden in CPUID and disabled in `CR4`.
//!   The Ring-0 `LSTAR` stub swaps to a per-vCPU Slot-0 scratch area via
//!   `MSR_KERNEL_GS_BASE`, saves `ds`, `es`, `fs`, `gs`, `MSR_FS_BASE`, and
//!   guest `GS.base` before `out 0x80, al`, and swaps back — keeping the hot
//!   syscall path on `KVM_SYNC_X86_REGS` alone (avoiding `KVM_SYNC_X86_SREGS`'s
//!   nested-VMX `vmread` cost). Exceptions and async exits read `KVM_GET_SREGS`.
//! - Signal requirement: host threads executing [`rvisor_kernel_core::Platform::run`]
//!   MUST leave `SIGUSR1` unblocked so cross-thread `kick` and TLB shootdowns
//!   interrupt `KVM_RUN` promptly (together with mandatory `KVM_CAP_IMMEDIATE_EXIT`).

mod cpu_profile;
mod cpuid;
mod dirty;
pub mod machine;
mod machine_state;
mod machine_view;
mod memslots;
mod mm_ops;
mod page_table;
mod platform_ops;
mod sys_ram;
mod uapi;
mod vcpu;
mod vcpu_ops;

#[cfg(test)]
mod tests;

pub use cpu_profile::{CpuGenTag, CpuVendor};
pub use machine::{
    X86_64, X86_64BootState, X86_64IrqChip, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};
pub use page_table::KvmPageTableStats;

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_arch::x86_64::CpuFeatures;
use rvisor_kernel_core::{PlatformError, RegionId, SpaceId, VcpuId};

use crate::host::BackingRegistry;
use crate::xsave::HostXsave;

use super::sys::{
    KVM_CAP_IMMEDIATE_EXIT, KVM_CAP_NR_MEMSLOTS, KVM_CAP_READONLY_MEM, KVM_CAP_VCPU_ATTRIBUTES,
    KVM_SET_USER_MEMORY_REGION, KvmUserspaceMemoryRegion, alloc_anon_ram, errno_to_platform_error,
    kvm_ioctl, unmap_ram,
};
use super::vm::{Kvm, Vm};
use cpuid::{detect_kvm_xsave, extract_cpu_features, query_supported_cpuid};
use memslots::{MemSlots, unregister_sys_ram_slot};
use page_table::{PageTableArena, build_kernel_pt_subtree, collect_user_pt_stats};
use sys_ram::{
    KVM_IDENTITY_MAP_GPA, KVM_TSS_GPA, PAGE_SIZE_USIZE, SYS_RAM_FIRST_VCPU_PAGE, SYS_RAM_GPA,
    SYS_RAM_SIZE, SYS_RAM_SLOT_ID, current_pid, ensure_kick_signal_handler,
    init_sys_ram_shared_pages, send_kick_signal,
};
use uapi::{
    KVM_CAP_EXT_CPUID, KVM_CAP_SYNC_REGS, KVM_CAP_XCRS, KVM_CAP_XSAVE, KVM_RUN_MIN_SYNC_MMAP_SIZE,
    KVM_SET_IDENTITY_MAP_ADDR, KVM_SET_TSS_ADDR, KVM_SYNC_X86_REGS, KVM_SYNC_X86_SREGS,
    KvmCpuidEntry2,
};
use vcpu::{SpaceHandle, SpaceTable, Vcpu, VcpuNotify, VcpuTable};

/// Dirty-page tracking backend selected by [`KvmPlatform`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum KvmDirtyMode {
    /// Automatic selection: prefer `KVM_CAP_DIRTY_LOG_RING` when supported by
    /// the host kernel, falling back to legacy `KVM_GET_DIRTY_LOG`.
    Auto,
    /// Legacy per-memslot `KVM_GET_DIRTY_LOG` bitmap path.
    LegacyBitmap,
    /// Per-vCPU `KVM_CAP_DIRTY_LOG_RING` + `KVM_RESET_DIRTY_RINGS` path.
    DirtyRing,
}

/// Linux x86-64 KVM execution platform (`K1`: warden on host).
///
/// Implements the object-safe [`rvisor_kernel_core::Platform`] trait using
/// `/dev/kvm`, per-address-space 4-level x86-64 guest page tables, whole-region
/// `KvmPlatform`-owned backing memslots from [`BackingRegistry`], native KVM
/// dirty logging (per-vCPU dirty ring when supported, with automatic fallback
/// to `KVM_GET_DIRTY_LOG`), CPUID masking (with AVX/AVX2/AVX-512 XSAVE pass-through),
/// FXSAVE/XSAVE FP state transfer, and latched cross-thread `kick`.
///
/// Host threads executing [`rvisor_kernel_core::Platform::run`] must keep `SIGUSR1`
/// unblocked so cross-thread `kick` and TLB shootdowns interrupt `KVM_RUN` promptly.
///
/// Lock hierarchy (outermost to innermost, never inverted):
/// `dirty_tracking_lock` -> `vcpu.exec` -> `vcpu_table` -> `memslots` -> `vcpu.dirty_ring.fetch_index` -> `pending_dirty`.
/// Never hold `memslots.write()` while locking `vcpu_table`, per-vCPU dirty rings, or `pending_dirty`.
pub struct KvmPlatform {
    /// Backing registry shared with [`crate::LinuxHost`] for resolving `RegionId`s.
    registry: Arc<BackingRegistry>,
    /// Cached process PID for `tgkill` kick / shootdown delivery.
    pid: i32,
    /// Open `/dev/kvm` file descriptor (kept open for the VM's lifetime).
    _kvm: Kvm,
    /// Open VM file descriptor (`KVM_CREATE_VM`).
    vm: Vm,
    /// Size of each vCPU's `kvm_run` mmap region (`KVM_GET_VCPU_MMAP_SIZE`).
    vcpu_mmap_size: usize,
    /// Active dirty-page tracking mode (resolved to `DirtyRing` or `LegacyBitmap`).
    dirty_mode: KvmDirtyMode,
    /// Per-vCPU dirty ring byte size (`0` when `dirty_mode == LegacyBitmap`).
    dirty_ring_size: usize,
    /// Host KVM capability flags.
    has_xsave: bool,
    has_xcrs: bool,
    has_sync_regs: bool,
    /// `KVM_VCPU_TSC_OFFSET` is settable, so every vCPU runs with guest TSC == host TSC.
    has_tsc_offset_ctrl: bool,
    /// Platform-wide KVM standard-format XSAVE layout (intersected with `KVM_VECTOR_XCR0`).
    xsave: HostXsave,
    /// Cached `KVM_GET_SUPPORTED_CPUID` entries.
    supported_cpuid: Vec<KvmCpuidEntry2>,
    /// Host virtual address of Slot 0 (2 MiB System RAM: IDT, stubs, per-vCPU pages).
    sys_ram_base: usize,
    /// GPA of the shared supervisor-only kernel PDPT installed at `PML4[256]`.
    kernel_pdpt_gpa: u64,
    /// Serializes `set_dirty_tracking` enable/disable transitions so a concurrent
    /// enable cannot race between flipping memslots and draining dirty rings /
    /// flushing deferred slot IDs during disable.
    dirty_tracking_lock: Mutex<()>,
    /// VM-wide native dirty logging toggle.
    dirty_tracking: AtomicBool,
    /// Strictly increasing generation bumped on every `set_dirty_tracking(false)`
    /// (under `memslots.write()`, before clearing `pending_dirty`) so an in-flight
    /// `drain_vcpu_dirty_ring()` from a previous window discards its stale entries.
    dirty_epoch: AtomicU64,
    /// Set when `KVM_RESET_DIRTY_RINGS` fails so the next `take_dirty_ring`
    /// reports every dirty-logged page as dirty.
    dirty_ring_unknown: AtomicBool,
    /// Lock-free mirror of `!memslots.deferred_free_slot_ids.is_empty()`.
    has_deferred_slot_ids: Arc<AtomicBool>,
    /// Translated `(RegionId, page_offset)` dirty entries drained from vCPU dirty
    /// rings during `KVM_EXIT_DIRTY_RING_FULL` or `destroy_vcpu` before `take_dirty`.
    pending_dirty: Mutex<Vec<(RegionId, u64)>>,
    /// Guest backing memslots & reverse map (also serializes slot ID allocation).
    memslots: RwLock<MemSlots>,
    /// Address spaces & 4-level page-table arena.
    space_table: Mutex<SpaceTable>,
    /// Live vCPUs & Slot 0 per-vCPU page allocator.
    vcpu_table: RwLock<VcpuTable>,
    #[cfg(test)]
    lstar_async_exits: AtomicU64,
    #[cfg(test)]
    last_async_rip: AtomicU64,
}

// SAFETY: All internal mutable state is protected by locks or atomics; `sys_ram_base`
// is a static mmap whose shared pages (0..2) are read-only after init and whose
// per-vCPU pages (2..512) are exclusively owned by each vCPU's `exec` mutex.
unsafe impl Send for KvmPlatform {}
unsafe impl Sync for KvmPlatform {}

impl Drop for KvmPlatform {
    fn drop(&mut self) {
        // 1. Drop all vCPUs first (closes vCPU fds and drops `Arc<VcpuNotify>`,
        //    which unmaps every `kvm_run`).
        {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.vcpus.clear();
        }
        // 2. Unregister every KVM memslot (`memory_size = 0`) BEFORE unmapping
        //    backing VMAs and internal RAM slabs so KVM releases all MMU
        //    references cleanly before `munmap` and `vm_fd`/`kvm_fd` close.
        let vm_raw = self.vm.as_raw_fd();
        {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.unmap_all_with_vm(vm_raw);
        }
        {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.spaces.clear();
            st.arena.unmap_all_with_vm(vm_raw);
        }
        unregister_sys_ram_slot(vm_raw);
        unmap_ram(self.sys_ram_base, SYS_RAM_SIZE);
        self.sys_ram_base = 0;
    }
}

impl KvmPlatform {
    /// Open `/dev/kvm`, create a VM, and initialize internal Ring-0 system RAM
    /// and page-table arena memslots using the global [`BackingRegistry`].
    ///
    /// Returns `Err(PlatformError::Unsupported)` cleanly (never panicking) when
    /// the host page size is not 4 KiB, `/dev/kvm` is absent or inaccessible,
    /// or required KVM capabilities (`KVM_CAP_EXT_CPUID`, `KVM_CAP_IMMEDIATE_EXIT`)
    /// are unavailable.
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a [`KvmPlatform`] wired to a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_inner(registry, true, KvmDirtyMode::Auto)
    }

    /// Create a [`KvmPlatform`] wired to a specific [`BackingRegistry`] with an
    /// explicit [`KvmDirtyMode`] (e.g., `LegacyBitmap` or `DirtyRing` for testing
    /// and benchmarking).
    ///
    /// Returns `Err(PlatformError::Unsupported)` if `KvmDirtyMode::DirtyRing` is
    /// explicitly requested on a host kernel without `KVM_CAP_DIRTY_LOG_RING`.
    pub fn with_registry_and_dirty_mode(
        registry: Arc<BackingRegistry>,
        dirty_mode: KvmDirtyMode,
    ) -> Result<Self, PlatformError> {
        Self::with_registry_inner(registry, true, dirty_mode)
    }

    /// Create a [`KvmPlatform`] with `KVM_CAP_SYNC_REGS` forced off so every
    /// vCPU entry/exit exercises the `KVM_SET_REGS` / `KVM_GET_REGS` /
    /// `KVM_SET_SREGS` ioctl fallback path. Intended for fallback-path testing.
    #[doc(hidden)]
    pub fn with_registry_without_sync_regs(
        registry: Arc<BackingRegistry>,
    ) -> Result<Self, PlatformError> {
        Self::with_registry_inner(registry, false, KvmDirtyMode::Auto)
    }

    /// Return whether `KVM_CAP_SYNC_REGS` is enabled on this instance.
    #[doc(hidden)]
    pub fn has_sync_regs(&self) -> bool {
        self.has_sync_regs
    }

    /// Whether guest `rdtsc` returns the host TSC (`KVM_VCPU_TSC_OFFSET` pinned to `0`
    /// on every vCPU), which a host-calibrated vDSO `vvar` page relies on.
    pub fn guest_tsc_is_host_tsc(&self) -> bool {
        self.has_tsc_offset_ctrl
    }

    /// Return the resolved dirty-page tracking mode active on this instance
    /// (`KvmDirtyMode::DirtyRing` or `KvmDirtyMode::LegacyBitmap`).
    pub fn dirty_mode(&self) -> KvmDirtyMode {
        self.dirty_mode
    }

    fn with_registry_inner(
        registry: Arc<BackingRegistry>,
        allow_sync_regs: bool,
        requested_dirty_mode: KvmDirtyMode,
    ) -> Result<Self, PlatformError> {
        if crate::sys::host_page_size() != PAGE_SIZE_USIZE {
            return Err(PlatformError::Unsupported);
        }

        let kvm = Kvm::open()?;

        let ext_cpuid = kvm.check_extension(KVM_CAP_EXT_CPUID);
        if ext_cpuid <= 0 {
            return Err(PlatformError::Unsupported);
        }

        let has_immediate_exit = kvm.check_extension(KVM_CAP_IMMEDIATE_EXIT) > 0;
        if !has_immediate_exit {
            return Err(PlatformError::Unsupported);
        }

        let nr_memslots = kvm.check_extension(KVM_CAP_NR_MEMSLOTS);
        let max_memslots = u32::try_from(nr_memslots.max(32)).unwrap_or(u32::MAX);

        let has_xsave = kvm.check_extension(KVM_CAP_XSAVE) > 0;
        let has_xcrs = kvm.check_extension(KVM_CAP_XCRS) > 0;
        let has_tsc_offset_ctrl = kvm.check_extension(KVM_CAP_VCPU_ATTRIBUTES) > 0;
        let has_readonly_mem = kvm.check_extension(KVM_CAP_READONLY_MEM) > 0;
        let sync_regs_cap = kvm.check_extension(KVM_CAP_SYNC_REGS);

        let vcpu_mmap_size = kvm.vcpu_mmap_size()?;

        let has_sync_regs = allow_sync_regs
            && ((sync_regs_cap as u64) & (KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS))
                == (KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS)
            && vcpu_mmap_size >= KVM_RUN_MIN_SYNC_MMAP_SIZE;

        let supported_cpuid = query_supported_cpuid(kvm.as_raw_fd())?;
        let xsave = detect_kvm_xsave(has_xsave, has_xcrs, &supported_cpuid);

        let vm = kvm.create_vm(0)?;

        // Configure dirty-page tracking mode on `vm` BEFORE creating any vCPUs.
        let (dirty_mode, dirty_ring_size) = match requested_dirty_mode {
            KvmDirtyMode::LegacyBitmap => (KvmDirtyMode::LegacyBitmap, 0),
            KvmDirtyMode::Auto => match vm.enable_dirty_ring() {
                Some(ring_bytes) => (KvmDirtyMode::DirtyRing, ring_bytes),
                None => (KvmDirtyMode::LegacyBitmap, 0),
            },
            KvmDirtyMode::DirtyRing => match vm.enable_dirty_ring() {
                Some(ring_bytes) => (KvmDirtyMode::DirtyRing, ring_bytes),
                None => return Err(PlatformError::Unsupported),
            },
        };

        // Install the process-wide `SIGUSR1` kick handler only AFTER `/dev/kvm`,
        // required capabilities, and `KVM_CREATE_VM` succeed so `Unsupported`
        // leaves zero process-wide side effects.
        ensure_kick_signal_handler()?;

        // Configure legacy VMX TSS and identity-map addresses inside the reserved
        // x86 MMIO hole below 4 GiB (required on Intel VMX; benign on AMD SVM).
        kvm_ioctl(vm.as_raw_fd(), KVM_SET_TSS_ADDR, KVM_TSS_GPA as c_long)
            .map_err(errno_to_platform_error)?;
        let id_map_gpa = KVM_IDENTITY_MAP_GPA;
        kvm_ioctl(
            vm.as_raw_fd(),
            KVM_SET_IDENTITY_MAP_ADDR,
            (&raw const id_map_gpa) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        // Slot 0: 2 MiB System RAM (shared IDT, Ring-0 stubs, per-vCPU GDT/TSS/stacks).
        let sys_ram_base = alloc_anon_ram(SYS_RAM_SIZE)?;
        init_sys_ram_shared_pages(sys_ram_base);
        let sys_mem = KvmUserspaceMemoryRegion {
            slot: SYS_RAM_SLOT_ID,
            flags: 0,
            guest_phys_addr: SYS_RAM_GPA,
            memory_size: SYS_RAM_SIZE as u64,
            userspace_addr: sys_ram_base as u64,
        };
        if let Err(err) = kvm_ioctl(
            vm.as_raw_fd(),
            KVM_SET_USER_MEMORY_REGION,
            (&raw const sys_mem) as c_long,
        ) {
            unmap_ram(sys_ram_base, SYS_RAM_SIZE);
            return Err(errno_to_platform_error(err));
        }

        // Slot 1: initial 16 MiB page-table arena slab + shared supervisor kernel subtree.
        let mut arena = match PageTableArena::new(vm.as_raw_fd(), 1) {
            Ok(a) => a,
            Err(e) => {
                unregister_sys_ram_slot(vm.as_raw_fd());
                unmap_ram(sys_ram_base, SYS_RAM_SIZE);
                return Err(e);
            }
        };
        let kernel_pdpt_gpa = match build_kernel_pt_subtree(&mut arena, vm.as_raw_fd()) {
            Ok(gpa) => gpa,
            Err(e) => {
                arena.unmap_all_with_vm(vm.as_raw_fd());
                unregister_sys_ram_slot(vm.as_raw_fd());
                unmap_ram(sys_ram_base, SYS_RAM_SIZE);
                return Err(e);
            }
        };

        let has_deferred_slot_ids = Arc::new(AtomicBool::new(false));
        Ok(Self {
            registry,
            pid: current_pid(),
            _kvm: kvm,
            vm,
            vcpu_mmap_size,
            dirty_mode,
            dirty_ring_size,
            has_xsave,
            has_xcrs,
            has_sync_regs,
            has_tsc_offset_ctrl,
            xsave,
            supported_cpuid,
            sys_ram_base,
            kernel_pdpt_gpa,
            dirty_tracking_lock: Mutex::new(()),
            dirty_tracking: AtomicBool::new(false),
            dirty_epoch: AtomicU64::new(0),
            dirty_ring_unknown: AtomicBool::new(false),
            has_deferred_slot_ids: Arc::clone(&has_deferred_slot_ids),
            pending_dirty: Mutex::new(Vec::new()),
            memslots: RwLock::new(MemSlots::new(
                max_memslots,
                has_readonly_mem,
                dirty_mode == KvmDirtyMode::DirtyRing,
                has_deferred_slot_ids,
            )),
            space_table: Mutex::new(SpaceTable {
                spaces: HashMap::new(),
                arena,
                next_space_id: 1,
            }),
            vcpu_table: RwLock::new(VcpuTable {
                vcpus: HashMap::new(),
                free_sys_pages: Vec::new(),
                next_sys_page: SYS_RAM_FIRST_VCPU_PAGE,
                next_vcpu_id: 0,
                next_kvm_vcpu_idx: 0,
            }),
            #[cfg(test)]
            lstar_async_exits: AtomicU64::new(0),
            #[cfg(test)]
            last_async_rip: AtomicU64::new(0),
        })
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> &Arc<BackingRegistry> {
        &self.registry
    }

    /// Return the host KVM-supported guest [`CpuFeatures`] baseline
    /// (exposing host+KVM vector features matching `caps().fp_state` while stripping
    /// `FSGSBASE`, `MPX`, `PKU`/`OSPKE`, `AMX`, `AVX10`, and `APX`).
    ///
    /// Callers can mask bits off this descriptor and pass the reduced set in
    /// [`rvisor_kernel_core::VcpuConfig::cpu_features`].
    pub fn host_cpu_features(&self) -> CpuFeatures {
        extract_cpu_features(&self.supported_cpuid, &self.xsave)
    }

    /// Return the number of currently registered guest backing memslots
    /// (excluding internal system RAM and page-table arena slots).
    pub fn backing_memslot_count(&self) -> usize {
        self.memslots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .slots
            .len()
    }

    /// Inspect user page-table structure (`huge_pdes`, `small_ptes`, `pt_pages`)
    /// for a live [`SpaceId`].
    pub fn page_table_stats(&self, space: SpaceId) -> Result<KvmPageTableStats, PlatformError> {
        let st = self
            .space_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let aspace = st
            .spaces
            .get(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        Ok(collect_user_pt_stats(&st.arena, aspace.pml4))
    }

    /// Return the current TLB generation counter for a live [`SpaceId`].
    pub fn debug_space_tlb_gen(&self, space: SpaceId) -> Result<u64, PlatformError> {
        let handle = self.lookup_space_handle(space)?;
        Ok(handle.tlb_gen.load(Ordering::Acquire))
    }

    fn lookup_vcpu(&self, vcpu: VcpuId) -> Result<Arc<Vcpu>, PlatformError> {
        let vt = self
            .vcpu_table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let found = vt
            .vcpus
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        if found.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(found)
    }

    fn lookup_space_handle(&self, space: SpaceId) -> Result<Arc<SpaceHandle>, PlatformError> {
        let st = self
            .space_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.spaces
            .get(&space)
            .map(|s| Arc::clone(&s.handle))
            .ok_or(PlatformError::InvalidArgument)
    }

    /// Kick any vCPU currently executing inside `space` with an older TLB
    /// generation (or any generation when `target_gen == u64::MAX`, used by
    /// `destroy_address_space`) and wait until it leaves guest mode (or has
    /// reloaded `CR3` at `>= target_gen`).
    fn shootdown_space(&self, space: SpaceId, target_gen: u64) {
        let needs_wait = |notify: &VcpuNotify| -> bool {
            notify.active_space.load(Ordering::SeqCst) == space.0
                && (target_gen == u64::MAX
                    || notify.running_tlb_gen.load(Ordering::SeqCst) < target_gen)
        };

        let notifies: Vec<Arc<VcpuNotify>> = {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.vcpus
                .values()
                .filter(|v| needs_wait(&v.notify))
                .map(|v| Arc::clone(&v.notify))
                .collect()
        };

        if notifies.is_empty() {
            return;
        }

        for notify in &notifies {
            notify.shootdown_pending.store(true, Ordering::SeqCst);
            notify.immediate_exit_atomic().store(1, Ordering::SeqCst);
            let tid = notify.run_tid.load(Ordering::SeqCst);
            if tid > 0 {
                send_kick_signal(self.pid, tid);
            }
        }

        let mut spins = 0u32;
        for notify in &notifies {
            while needs_wait(notify) {
                notify.immediate_exit_atomic().store(1, Ordering::SeqCst);
                let tid = notify.run_tid.load(Ordering::SeqCst);
                if tid > 0 {
                    send_kick_signal(self.pid, tid);
                }
                spins = spins.saturating_add(1);
                if spins < 16 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
            }
        }
    }
}
