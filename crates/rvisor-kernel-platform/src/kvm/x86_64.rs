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
//!     (`KVM_MEM_LOG_DIRTY_PAGES` + `KVM_GET_DIRTY_LOG`).
//! - FP/XSAVE & CPUID consistency: `caps().fp_state` advertises the host+KVM
//!   standard-format XSAVE layout intersected with `FPSSE | YMM | AVX-512` (within
//!   `KvmXsave`'s 4096-byte buffer), falling back to 512-byte [`FXSAVE_FP_LAYOUT`]
//!   when KVM lacks `KVM_CAP_XSAVE` or `KVM_CAP_XCRS`. Guest CPUID and `XCR0`
//!   match the advertised vector features (always stripping `FSGSBASE`, `MPX`,
//!   `PKU`/`OSPKE`, `AMX`, `AVX10`, and `APX`), and `get_fp_state`/`set_fp_state`
//!   transfer the full XSAVE image filtered to each vCPU's `XCR0`.
//! - Segment readback: `FSGSBASE` is hidden in CPUID and disabled in `CR4`.
//!   The Ring-0 `LSTAR` stub swaps to a per-vCPU Slot-0 scratch area via
//!   `MSR_KERNEL_GS_BASE`, saves `ds`, `es`, `fs`, `gs`, `MSR_FS_BASE`, and
//!   guest `GS.base` before `out 0x80, al`, and swaps back — keeping the hot
//!   syscall path on `KVM_SYNC_X86_REGS` alone (avoiding `KVM_SYNC_X86_SREGS`'s
//!   nested-VMX `vmread` cost). Exceptions and async exits read `KVM_GET_SREGS`.
//! - Signal requirement: host threads executing [`Platform::run`] MUST leave
//!   `SIGUSR1` unblocked so cross-thread `kick` and TLB shootdowns interrupt
//!   `KVM_RUN` promptly (together with mandatory `KVM_CAP_IMMEDIATE_EXIT`).

mod cpuid;
pub mod machine;
mod machine_state;
mod machine_view;
mod uapi;

pub use machine::{
    X86_64, X86_64BootState, X86_64IrqChip, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};

use core::arch::naked_asm;
use core::ffi::{c_int, c_long};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rvisor_kernel_abi::signal::{
    BUS_ADRALN, KernelSigAction, SA_RESTORER, SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGSEGV,
    SIGSET_SIZE, SIGTRAP, SIGUSR1, SigSet,
};
use rvisor_kernel_arch::x86_64::{
    CANONICAL_USER_MAX, CpuFeatures, FpState, PAGE_SIZE, USER_CS, USER_DS, USER32_CS,
    X86_64_LAYOUT, XFEATURE_MASK_FPSSE, eflags,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, DirtyRange, Exit, GuestRange, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use crate::host::{BackingEntry, BackingRegistry, OwnedFd as HostOwnedFd, RegionKind};
use crate::xsave::HostXsave;

use super::dirty_ring::VcpuDirtyRing;
use super::sys::{
    EAGAIN, EFAULT, EINTR, EIO, KVM_CAP_IMMEDIATE_EXIT, KVM_CAP_NR_MEMSLOTS, KVM_CAP_READONLY_MEM,
    KVM_CAP_VCPU_ATTRIBUTES, KVM_EXIT_DIRTY_RING_FULL, KVM_EXIT_FAIL_ENTRY, KVM_EXIT_HLT,
    KVM_EXIT_INTERNAL_ERROR, KVM_EXIT_INTR, KVM_EXIT_IO, KVM_EXIT_MMIO, KVM_EXIT_SHUTDOWN,
    KVM_GET_DIRTY_LOG, KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY, KVM_RUN, KVM_SET_DEVICE_ATTR,
    KVM_SET_USER_MEMORY_REGION, KvmDeviceAttr, KvmDirtyLog, KvmUserspaceMemoryRegion, MAP_FAILED,
    MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE, alloc_anon_ram, errno_to_platform_error,
    kvm_ioctl, last_errno, mmap, reset_dirty_rings, syscall, unmap_ram,
};
use super::vm::{Kvm, RunPage, Vm};
use cpuid::{
    build_vcpu_cpuid, detect_kvm_xsave, extract_cpu_features, query_supported_cpuid, set_vcpu_cpuid,
};
use uapi::{
    KVM_CAP_EXT_CPUID, KVM_CAP_SYNC_REGS, KVM_CAP_XCRS, KVM_CAP_XSAVE, KVM_GET_FPU, KVM_GET_MSRS,
    KVM_GET_REGS, KVM_GET_SREGS, KVM_GET_VCPU_EVENTS, KVM_GET_XSAVE, KVM_RUN_MIN_SYNC_MMAP_SIZE,
    KVM_RUN_OFF_DIRTY_REGS, KVM_RUN_OFF_IO_PORT, KVM_RUN_OFF_SYNC_REGS, KVM_RUN_OFF_SYNC_SREGS,
    KVM_RUN_OFF_VALID_REGS, KVM_SET_DEBUGREGS, KVM_SET_FPU, KVM_SET_IDENTITY_MAP_ADDR,
    KVM_SET_MSRS, KVM_SET_REGS, KVM_SET_SREGS, KVM_SET_TSS_ADDR, KVM_SET_VCPU_EVENTS, KVM_SET_XCRS,
    KVM_SET_XSAVE, KVM_SYNC_X86_REGS, KVM_SYNC_X86_SREGS, KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET,
    KVM_XSAVE_MAX_SIZE, KvmCpuidEntry2, KvmDebugregs, KvmDtable, KvmFpu, KvmMsrEntry, KvmMsrs,
    KvmRegs, KvmSegment, KvmSregs, KvmVcpuEvents, KvmXcr, KvmXcrs, KvmXsave,
};

// ---------------------------------------------------------------------------
// Linux x86-64 syscall & errno constants
// ---------------------------------------------------------------------------

const SYS_RT_SIGACTION: c_long = crate::sys::SYS_RT_SIGACTION as c_long;
const SYS_IOCTL: c_long = crate::sys::SYS_IOCTL as c_long;
const SYS_GETPID: c_long = crate::sys::SYS_GETPID as c_long;
const SYS_TGKILL: c_long = crate::sys::SYS_TGKILL as c_long;

// Signal `si_code` values (`uapi/asm-generic/siginfo.h`).
const ILL_ILLOPC: i32 = 1;
const FPE_INTDIV: i32 = 1;
const FPE_FLTINV: i32 = 7;
const TRAP_TRACE: i32 = 2;

// ---------------------------------------------------------------------------
// x86-64 architectural constants
// ---------------------------------------------------------------------------

const PAGE_SIZE_USIZE: usize = PAGE_SIZE as usize;

/// High canonical supervisor-only kernel virtual address base (`PML4[256]`),
/// strictly outside Ring-3 canonical user space `[0, 0x0000_8000_0000_0000)`.
const KERNEL_VA_BASE: u64 = 0xffff_8000_0000_0000;
const KERNEL_PML4_INDEX: usize = 256;

/// Slot 0 (System RAM): 2 MiB at GPA 0.
/// - Page 0 (`+0x0000`): shared 4 KiB IDT (256 × 16-byte interrupt gates)
/// - Page 1 (`+0x1000`): shared Ring-0 syscall + exception hypercall stubs
/// - Pages 2..512 (`+0x2000..+0x20_0000`): per-vCPU GDT + 64-bit TSS + Ring-0 stack
const SYS_RAM_SLOT_ID: u32 = 0;
const SYS_RAM_GPA: u64 = 0x0000_0000;
const SYS_RAM_SIZE: usize = 2 * 1024 * 1024;
const SYS_RAM_PAGES: usize = SYS_RAM_SIZE / PAGE_SIZE_USIZE;
const SYS_RAM_FIRST_VCPU_PAGE: usize = 2;

const IDT_VA: u64 = KERNEL_VA_BASE;
const RING0_STUBS_VA: u64 = KERNEL_VA_BASE + PAGE_SIZE;
const LSTAR_VA: u64 = RING0_STUBS_VA;
const LSTAR_SWAPGS_ENTER_END: u64 = 0x03;
const LSTAR_CLOBBER_START: u64 = 0x3e;
const LSTAR_SWAPGS_EXIT_OFF: u64 = 0x87;
const LSTAR_OUT_OFF: u64 = 0x8a;
/// Offset of `sysretq` immediately after `out 0x80, al` (`0xe6 0x80`).
const LSTAR_SYSRET_VA: u64 = LSTAR_VA + 0x8c;
/// Ring-0 architectural TLB-flush + Ring-3 return stub (`mov rax, cr3; mov cr3, rax; pop rax; iretq`).
const TLB_FLUSH_STUB_OFFSET: usize = 0xa0;
const TLB_FLUSH_STUB_VA: u64 = RING0_STUBS_VA + TLB_FLUSH_STUB_OFFSET as u64;
const TLB_FLUSH_STUB_LEN: u64 = 9;
const TLB_FLUSH_POP_RAX_OFF: u64 = 6;
const IDT_STUB_OFFSET: usize = 0xc0;
const IDT_STUB_BASE_VA: u64 = RING0_STUBS_VA + IDT_STUB_OFFSET as u64;
const IDT_STUB_STRIDE: u64 = 4;
const NUM_EXC_VECTORS: usize = 32;

const PORT_SYSCALL: u16 = 0x80;
const PORT_EXC_BASE: u16 = 0x90;

/// Per-vCPU page offsets inside Slot 0.
const VCPU_GDT_OFFSET: usize = 0x000;
const VCPU_TSS_OFFSET: usize = 0x100;
const VCPU_SCRATCH_OFFSET: usize = 0x200;

#[inline]
const fn vcpu_scratch_va(sys_page_idx: usize) -> u64 {
    KERNEL_VA_BASE + (sys_page_idx as u64) * PAGE_SIZE + VCPU_SCRATCH_OFFSET as u64
}
const SCRATCH_OFF_RAX: usize = 0x00;
const SCRATCH_OFF_RCX: usize = 0x08;
const SCRATCH_OFF_RDX: usize = 0x10;
const SCRATCH_OFF_FS_BASE: usize = 0x18;
const SCRATCH_OFF_GS_BASE: usize = 0x20;
const SCRATCH_OFF_DS_SEL: usize = 0x28;
const KVM_VCPUEVENT_VALID_NMI_PENDING: u32 = 1 << 0;
const KVM_VCPUEVENT_VALID_SHADOW: u32 = 1 << 2;
const DR6_FIXED_1: u64 = 0xffff_0ff0;
const DR7_FIXED_1: u64 = 0x0400;
const VCPU_TSS_SIZE: usize = 104;
const VCPU_GDT_ENTRIES: usize = 9;
const VCPU_GDT_LIMIT: u16 = (VCPU_GDT_ENTRIES * 8 - 1) as u16;
const VCPU_TSS_LIMIT: u32 = (VCPU_TSS_SIZE - 1) as u32;

const KERNEL_CS_SEL: u16 = 0x08;
const KERNEL_DS_SEL: u16 = 0x10;
const TSS_SEL: u16 = 0x38;

/// Page-table arena GPA window: `[2 MiB, 1 GiB)`, allocated in 16 MiB slabs.
const PT_ARENA_GPA_START: u64 = 0x0020_0000;
const PT_ARENA_GPA_LIMIT: u64 = 0x4000_0000;
const PT_SLAB_SIZE: usize = 16 * 1024 * 1024;

/// Intel VMX legacy real-mode TSS & identity-map addresses placed inside the
/// reserved x86 MMIO hole below 4 GiB, never colliding with RAM memslots.
const KVM_IDENTITY_MAP_GPA: u64 = 0xfffb_c000;
const KVM_TSS_GPA: u64 = 0xfffb_d000;

/// Guest backing memslots begin at 4 GiB, strictly above the x86 MMIO/APIC hole.
const BACKING_GPA_START: u64 = 0x1_0000_0000;

// Control registers & EFER.
const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_AM: u64 = 1 << 18;
const CR0_PG: u64 = 1 << 31;
const GUEST_CR0: u64 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_AM | CR0_PG;

const CR4_PAE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const CR4_OSXSAVE: u64 = 1 << 18;
const GUEST_CR4_BASE: u64 = CR4_PAE | CR4_OSFXSR | CR4_OSXMMEXCPT;

const EFER_SCE: u64 = 1 << 0;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;
const EFER_NXE: u64 = 1 << 11;
const GUEST_EFER: u64 = EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE;

// MSRs.
const MSR_STAR: u32 = 0xc000_0081;
const MSR_LSTAR: u32 = 0xc000_0082;
const MSR_CSTAR: u32 = 0xc000_0083;
const MSR_SFMASK: u32 = 0xc000_0084;
const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;

/// `MSR_STAR`: `SYSCALL` loads `CS = 0x08, SS = 0x10`; `SYSRETQ` loads
/// `SS = (0x23 + 8) | 3 = 0x2b (USER_DS)`, `CS = (0x23 + 16) | 3 = 0x33 (USER_CS)`.
const GUEST_MSR_STAR: u64 = (USER32_CS << 48) | ((KERNEL_CS_SEL as u64) << 32);
const GUEST_MSR_SFMASK: u64 =
    eflags::IF | eflags::DF | eflags::TF | eflags::NT | eflags::RF | eflags::AC | eflags::IOPL;

/// Allowed Ring-3 `RFLAGS` bits (never permits `IOPL`, `NT`, `VM`, `VIF`, `VIP`).
const USER_RFLAGS_MASK: u64 = eflags::CF
    | eflags::PF
    | eflags::AF
    | eflags::ZF
    | eflags::SF
    | eflags::TF
    | eflags::IF
    | eflags::DF
    | eflags::OF
    | eflags::RF
    | eflags::AC
    | eflags::ID;

// 4-level x86-64 PTE / 2 MiB huge PDE flags.
const HUGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;
const HUGE_PAGE_PAGES: u64 = HUGE_PAGE_SIZE / PAGE_SIZE;
const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_USER: u64 = 1 << 2;
const PTE_ACCESSED: u64 = 1 << 5;
const PTE_DIRTY: u64 = 1 << 6;
/// Hardware-managed Accessed/Dirty bits ignored when checking whether a leaf
/// PTE or 2 MiB huge PDE actually changed protection.
const PTE_HW_AD_MASK: u64 = PTE_ACCESSED | PTE_DIRTY;
/// Hardware Page Size bit in a PDE: maps a 2 MiB leaf page directly without a PT level.
const PDE_PS: u64 = 1 << 7;
/// Software-available bit 9: page has a backing GPA installed even when `PTE_PRESENT == 0`
/// (e.g. `Prot::NONE`), so subsequent `Platform::protect` can restore access permissions.
const PTE_SW_MAPPED: u64 = 1 << 9;
/// Software-available bit 10: underlying backing region allows write mappings.
const PTE_SW_BACKING_WRITABLE: u64 = 1 << 10;
const PTE_NX: u64 = 1 << 63;
const PTE_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
/// Physical-address bits `[51:21]` of a 2 MiB leaf PDE (bits `[20:13]` are reserved 0;
/// bit 12 is PAT = 0).
const PDE_HUGE_ADDR_MASK: u64 = 0x000f_ffff_ffe0_0000;
/// Hardware and software leaf attributes preserved when splitting a 2 MiB PDE into 512 4 KiB PTEs.
const LEAF_PRESERVE_MASK: u64 = PTE_PRESENT
    | PTE_WRITABLE
    | PTE_USER
    | PTE_ACCESSED
    | PTE_DIRTY
    | PTE_SW_MAPPED
    | PTE_SW_BACKING_WRITABLE
    | PTE_NX;

// ---------------------------------------------------------------------------
// Direct libc / Linux FFI
// ---------------------------------------------------------------------------

#[inline]
fn current_pid() -> i32 {
    // SAFETY: `SYS_GETPID` takes no arguments and cannot fail.
    unsafe { syscall(SYS_GETPID) as i32 }
}

#[inline]
fn current_tid() -> i32 {
    crate::sys::gettid()
}

#[inline]
fn send_kick_signal(pid: i32, tid: i32) {
    // SAFETY: `SYS_TGKILL` sends `SIGUSR1` to a thread within our own process.
    let _ = unsafe { syscall(SYS_TGKILL, pid as c_long, tid as c_long, SIGUSR1 as c_long) };
}

/// No-op `SIGUSR1` handler installed without `SA_RESTART` so `KVM_RUN`
/// returns `-EINTR` cleanly on cross-thread `kick` or TLB shootdown.
extern "C" fn kick_sigusr1_handler(_sig: c_int) {}

/// Signal-return trampoline for raw `SYS_rt_sigaction` on Linux x86-64.
/// Works identically under both glibc and musl with zero libc struct mismatch.
#[unsafe(naked)]
extern "C" fn kick_sigusr1_restorer() {
    naked_asm!("mov eax, 15", "syscall");
}

static KICK_SIGNAL_INIT: OnceLock<Result<(), i32>> = OnceLock::new();

/// Install a process-wide no-op `SIGUSR1` handler without `SA_RESTART` so
/// cross-thread `tgkill(SIGUSR1)` interrupts `KVM_RUN` with `-EINTR`.
///
/// Host threads executing [`Platform::run`] must keep `SIGUSR1` unblocked in
/// their thread signal mask.
fn ensure_kick_signal_handler() -> Result<(), PlatformError> {
    let res = KICK_SIGNAL_INIT.get_or_init(|| {
        let act = KernelSigAction {
            handler: kick_sigusr1_handler as *const () as usize as u64,
            // Explicitly omit SA_RESTART so KVM_RUN returns -EINTR.
            flags: SA_RESTORER,
            restorer: kick_sigusr1_restorer as *const () as usize as u64,
            mask: SigSet::EMPTY,
        };
        // SAFETY: `act` matches the Linux x86-64 kernel `struct sigaction` ABI
        // (`sizeof(sigset_t) == 8`), with valid `SA_RESTORER` trampoline.
        let rc = unsafe {
            syscall(
                SYS_RT_SIGACTION,
                SIGUSR1 as c_long,
                (&raw const act) as c_long,
                0 as c_long,
                SIGSET_SIZE as c_long,
            )
        };
        if rc < 0 { Err(last_errno()) } else { Ok(()) }
    });
    (*res).map_err(errno_to_platform_error)
}

// ---------------------------------------------------------------------------
// GDT / IDT / TSS / Ring-0 stub initialization in Slot 0
// ---------------------------------------------------------------------------

fn write_u16_le(base: usize, off: usize, val: u16) {
    // SAFETY: Caller guarantees `[base + off .. base + off + 2)` lies within Slot 0.
    unsafe {
        core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 2);
    }
}

fn write_u32_le(base: usize, off: usize, val: u32) {
    // SAFETY: Caller guarantees `[base + off .. base + off + 4)` lies within Slot 0.
    unsafe {
        core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 4);
    }
}

fn write_u64_le(base: usize, off: usize, val: u64) {
    // SAFETY: Caller guarantees `[base + off .. base + off + 8)` lies within Slot 0.
    unsafe {
        core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 8);
    }
}

fn read_u64_le(base: usize, off: usize) -> u64 {
    let mut bytes = [0u8; 8];
    // SAFETY: Caller guarantees `[base + off .. base + off + 8)` lies within Slot 0.
    unsafe {
        core::ptr::copy_nonoverlapping((base + off) as *const u8, bytes.as_mut_ptr(), 8);
    }
    u64::from_le_bytes(bytes)
}

/// Populate Page 0 (IDT) and Page 1 (Ring-0 LSTAR + IDT hypercall stubs) of Slot 0.
fn init_sys_ram_shared_pages(sys_ram_base: usize) {
    let idt_host = sys_ram_base;
    let stubs_host = sys_ram_base + PAGE_SIZE_USIZE;

    // 1. LSTAR syscall stub at `LSTAR_VA`: swapgs to per-vCPU Slot-0 scratch, snapshot
    //    ds/es/fs/gs + MSR_FS_BASE + guest GS.base, restore rax/rcx/rdx, swapgs, out 0x80, sysretq.
    #[rustfmt::skip]
    let lstar_code: [u8; 143] = [
        // 0x00: swapgs
        0x0f, 0x01, 0xf8,
        // 0x03: mov gs:[0x00], rax; mov gs:[0x08], rcx; mov gs:[0x10], rdx
        0x65, 0x48, 0x89, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00,
        0x65, 0x48, 0x89, 0x0c, 0x25, 0x08, 0x00, 0x00, 0x00,
        0x65, 0x48, 0x89, 0x14, 0x25, 0x10, 0x00, 0x00, 0x00,
        // 0x1e: mov word ptr gs:[0x28..0x2e], ds/es/fs/gs
        0x65, 0x8c, 0x1c, 0x25, 0x28, 0x00, 0x00, 0x00,
        0x65, 0x8c, 0x04, 0x25, 0x2a, 0x00, 0x00, 0x00,
        0x65, 0x8c, 0x24, 0x25, 0x2c, 0x00, 0x00, 0x00,
        0x65, 0x8c, 0x2c, 0x25, 0x2e, 0x00, 0x00, 0x00,
        // 0x3e: mov ecx, 0xc0000100 (MSR_FS_BASE); rdmsr; store edx:eax -> gs:[0x18]
        0xb9, 0x00, 0x01, 0x00, 0xc0, 0x0f, 0x32,
        0x65, 0x89, 0x04, 0x25, 0x18, 0x00, 0x00, 0x00,
        0x65, 0x89, 0x14, 0x25, 0x1c, 0x00, 0x00, 0x00,
        // 0x55: mov ecx, 0xc0000102 (MSR_KERNEL_GS_BASE); rdmsr; store edx:eax -> gs:[0x20]
        0xb9, 0x02, 0x01, 0x00, 0xc0, 0x0f, 0x32,
        0x65, 0x89, 0x04, 0x25, 0x20, 0x00, 0x00, 0x00,
        0x65, 0x89, 0x14, 0x25, 0x24, 0x00, 0x00, 0x00,
        // 0x6c: restore rax, rcx, rdx from gs:[0x00..0x18]
        0x65, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00,
        0x65, 0x48, 0x8b, 0x0c, 0x25, 0x08, 0x00, 0x00, 0x00,
        0x65, 0x48, 0x8b, 0x14, 0x25, 0x10, 0x00, 0x00, 0x00,
        // 0x87: swapgs; 0x8a: out 0x80, al; 0x8c: sysretq
        0x0f, 0x01, 0xf8, 0xe6, PORT_SYSCALL as u8, 0x48, 0x0f, 0x07,
    ];
    // SAFETY: `lstar_code.len() == 143 <= TLB_FLUSH_STUB_OFFSET < PAGE_SIZE_USIZE`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            lstar_code.as_ptr(),
            stubs_host as *mut u8,
            lstar_code.len(),
        );
    }

    // 1b. Architectural TLB-flush + Ring-3 `iretq` stub at `TLB_FLUSH_STUB_VA`:
    //    `mov rax, cr3` (`0f 20 d8`)
    //    `mov cr3, rax` (`0f 22 d8`) -> unconditionally flushes all non-global guest TLB entries
    //    `pop rax`      (`58`)       -> restores user RAX
    //    `iretq`        (`48 cf`)    -> restores user RIP, CS=0x33, RFLAGS, RSP, SS=0x2b (CPL=3)
    let flush_code: [u8; 9] = [0x0f, 0x20, 0xd8, 0x0f, 0x22, 0xd8, 0x58, 0x48, 0xcf];
    // SAFETY: `TLB_FLUSH_STUB_OFFSET + 9 <= IDT_STUB_OFFSET < PAGE_SIZE_USIZE`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            flush_code.as_ptr(),
            (stubs_host + TLB_FLUSH_STUB_OFFSET) as *mut u8,
            flush_code.len(),
        );
    }

    // 2. IDT exception stubs (`0..32`) at `IDT_STUB_BASE_VA + vec * 4`:
    //    `out (0x90 + vec), al` (`0xe6 <port>`); `hlt; hlt`
    for vec in 0..NUM_EXC_VECTORS {
        let stub_off = IDT_STUB_OFFSET + vec * (IDT_STUB_STRIDE as usize);
        let stub_va = IDT_STUB_BASE_VA + (vec as u64) * IDT_STUB_STRIDE;
        let port = (PORT_EXC_BASE as u8) + (vec as u8);
        let stub_bytes: [u8; 4] = [0xe6, port, 0xf4, 0xf4];
        // SAFETY: `stub_off + 4 <= PAGE_SIZE_USIZE`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                stub_bytes.as_ptr(),
                (stubs_host + stub_off) as *mut u8,
                stub_bytes.len(),
            );
        }

        // 64-bit IDT interrupt gate (16 bytes).
        // `#BP` (3) and `#OF` (4) need DPL=3 (`0xee`) so Ring-3 `int3` / `into`
        // vector directly instead of raising `#GP`.
        let type_attr: u8 = if vec == 3 || vec == 4 { 0xee } else { 0x8e };
        let gate_off = vec * 16;
        write_u16_le(idt_host, gate_off, stub_va as u16);
        write_u16_le(idt_host, gate_off + 2, KERNEL_CS_SEL);
        // SAFETY: `gate_off + 5 < PAGE_SIZE_USIZE`.
        unsafe {
            *((idt_host + gate_off + 4) as *mut u8) = 0; // IST = 0
            *((idt_host + gate_off + 5) as *mut u8) = type_attr;
        }
        write_u16_le(idt_host, gate_off + 6, (stub_va >> 16) as u16);
        write_u32_le(idt_host, gate_off + 8, (stub_va >> 32) as u32);
        write_u32_le(idt_host, gate_off + 12, 0);
    }
}

/// Populate a per-vCPU page inside Slot 0 (`page_idx in 2..512`) with its own
/// GDT (including 16-byte 64-bit TSS descriptor) and 64-bit TSS (`RSP0 = page top`).
fn init_vcpu_sys_page(sys_ram_base: usize, page_idx: usize) {
    let page_host = sys_ram_base + page_idx * PAGE_SIZE_USIZE;
    let page_va = KERNEL_VA_BASE + (page_idx as u64) * PAGE_SIZE;

    // Zero the entire 4 KiB per-vCPU page first.
    // SAFETY: `page_idx < SYS_RAM_PAGES` so `[page_host .. page_host + 4096)` is inside Slot 0.
    unsafe {
        core::ptr::write_bytes(page_host as *mut u8, 0, PAGE_SIZE_USIZE);
    }

    let tss_va = page_va + VCPU_TSS_OFFSET as u64;
    let rsp0_va = page_va + PAGE_SIZE;

    // 16-byte 64-bit Busy TSS descriptor (GDT entries 7 & 8, selector 0x38).
    let tss_desc_lo: u64 = (VCPU_TSS_LIMIT as u64 & 0xffff)
        | ((tss_va & 0x00ff_ffff) << 16)
        | (0x8bu64 << 40) // Present=1, DPL=0, S=0 (system), Type=0xB (64-bit Busy TSS)
        | (((tss_va >> 24) & 0xff) << 56);
    let tss_desc_hi: u64 = tss_va >> 32;

    let gdt: [u64; VCPU_GDT_ENTRIES] = [
        0x0000_0000_0000_0000, // 0x00: Null
        0x00af_9b00_0000_ffff, // 0x08: KERNEL_CS (64-bit Ring-0 code, L=1, D/B=0, Accessed)
        0x00cf_9300_0000_ffff, // 0x10: KERNEL_DS (Ring-0 data, Accessed)
        0x0000_0000_0000_0000, // 0x18: Unused
        0x00cf_fb00_0000_ffff, // 0x23: USER32_CS (32-bit Ring-3 code, for MSR_STAR layout)
        0x00cf_f300_0000_ffff, // 0x2b: USER_DS (Ring-3 data/stack, Accessed)
        0x00af_fb00_0000_ffff, // 0x33: USER_CS (64-bit Ring-3 code, L=1, D/B=0, Accessed)
        tss_desc_lo,           // 0x38: 64-bit TSS low
        tss_desc_hi,           // 0x40: 64-bit TSS high
    ];

    for (i, &desc) in gdt.iter().enumerate() {
        write_u64_le(page_host, VCPU_GDT_OFFSET + i * 8, desc);
    }

    // 64-bit TSS: `rsp0` at offset 4, `iomap_base = 104` at offset 102 (disables I/O bitmap).
    write_u64_le(page_host, VCPU_TSS_OFFSET + 4, rsp0_va);
    write_u16_le(page_host, VCPU_TSS_OFFSET + 102, VCPU_TSS_SIZE as u16);
}

#[inline]
const fn kernel_cs_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0xffff_ffff,
        selector: KERNEL_CS_SEL,
        typ: 0xb, // Execute/Read, Accessed
        present: 1,
        dpl: 0,
        db: 0, // Must be 0 when L=1
        s: 1,
        l: 1,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

#[inline]
const fn kernel_ds_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0xffff_ffff,
        selector: KERNEL_DS_SEL,
        typ: 0x3, // Read/Write, Accessed
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

#[inline]
const fn user_cs_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0xffff_ffff,
        selector: USER_CS as u16,
        typ: 0xb, // Execute/Read, Accessed
        present: 1,
        dpl: 3,
        db: 0, // Must be 0 when L=1
        s: 1,
        l: 1,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

#[inline]
const fn user_ds_segment(selector: u16, base: u64) -> KvmSegment {
    KvmSegment {
        base,
        limit: 0xffff_ffff,
        selector,
        typ: 0x3, // Read/Write, Accessed
        present: 1,
        dpl: 3,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

/// Build the `KvmSegment` for a `ds`/`es`/`fs`/`gs` selector. Selectors Ring 3 could
/// not load fall back to the null segment (selector 0, base 0), matching Linux `loadsegment`
/// `#GP` fixup (`EX_TYPE_ZERO_REG` -> `mov seg, 0`).
#[inline]
const fn user_data_segment(raw: u64, base: u64) -> KvmSegment {
    if raw > u16::MAX as u64 {
        return user_ds_segment(0, 0);
    }
    let sel = raw as u16;
    if (sel & 0x4) != 0 {
        return user_ds_segment(0, 0);
    }
    match sel >> 3 {
        0 | 5 => user_ds_segment(sel, base),
        4 => KvmSegment {
            base,
            limit: 0xffff_ffff,
            selector: sel,
            typ: 0xb, // Execute/Read, Accessed
            present: 1,
            dpl: 3,
            db: 1,
            s: 1,
            l: 0,
            g: 1,
            avl: 0,
            unusable: 0,
            padding: 0,
        },
        6 => KvmSegment {
            base,
            limit: 0xffff_ffff,
            selector: sel,
            typ: 0xb, // Execute/Read, Accessed
            present: 1,
            dpl: 3,
            db: 0,
            s: 1,
            l: 1,
            g: 1,
            avl: 0,
            unusable: 0,
            padding: 0,
        },
        _ => user_ds_segment(0, 0),
    }
}

#[inline]
const fn tss_segment(tss_va: u64) -> KvmSegment {
    KvmSegment {
        base: tss_va,
        limit: VCPU_TSS_LIMIT,
        selector: TSS_SEL,
        typ: 0xb, // 64-bit Busy TSS
        present: 1,
        dpl: 0,
        db: 0,
        s: 0, // System segment
        l: 0,
        g: 0,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

#[inline]
const fn unusable_ldt_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0,
        selector: 0,
        typ: 0x2,
        present: 0,
        dpl: 0,
        db: 0,
        s: 0,
        l: 0,
        g: 0,
        avl: 0,
        unusable: 1,
        padding: 0,
    }
}

// ---------------------------------------------------------------------------
// Page-table arena & 4-level x86-64 guest page tables
// ---------------------------------------------------------------------------

#[derive(Copy, Clone)]
struct PtPage {
    gpa: u64,
    host_base: usize,
}

struct PtSlab {
    slot_id: u32,
    gpa_base: u64,
    host_base: usize,
    len: usize,
    next_offset: usize,
}

struct PageTableArena {
    slabs: Vec<PtSlab>,
    free_list: Vec<PtPage>,
    next_slab_gpa: u64,
}

impl PageTableArena {
    fn new(vm_fd: RawFd, slot_id: u32) -> Result<Self, PlatformError> {
        let mut arena = Self {
            slabs: Vec::new(),
            free_list: Vec::new(),
            next_slab_gpa: PT_ARENA_GPA_START,
        };
        arena.add_slab(vm_fd, slot_id)?;
        Ok(arena)
    }

    fn add_slab(&mut self, vm_fd: RawFd, slot_id: u32) -> Result<(), PlatformError> {
        let gpa_base = self.next_slab_gpa;
        let gpa_end = gpa_base
            .checked_add(PT_SLAB_SIZE as u64)
            .ok_or(PlatformError::OutOfMemory)?;
        if gpa_end > PT_ARENA_GPA_LIMIT {
            return Err(PlatformError::OutOfMemory);
        }

        let host_base = alloc_anon_ram(PT_SLAB_SIZE)?;
        let mem = KvmUserspaceMemoryRegion {
            slot: slot_id,
            flags: 0,
            guest_phys_addr: gpa_base,
            memory_size: PT_SLAB_SIZE as u64,
            userspace_addr: host_base as u64,
        };
        if let Err(err) = kvm_ioctl(
            vm_fd,
            KVM_SET_USER_MEMORY_REGION,
            (&raw const mem) as c_long,
        ) {
            unmap_ram(host_base, PT_SLAB_SIZE);
            return Err(errno_to_platform_error(err));
        }

        self.next_slab_gpa = gpa_end;
        self.slabs.push(PtSlab {
            slot_id,
            gpa_base,
            host_base,
            len: PT_SLAB_SIZE,
            next_offset: 0,
        });
        Ok(())
    }

    fn alloc_page<F>(&mut self, vm_fd: RawFd, alloc_slot: F) -> Result<PtPage, PlatformError>
    where
        F: FnOnce() -> Result<u32, PlatformError>,
    {
        if let Some(page) = self.free_list.pop() {
            // SAFETY: `page.host_base` is a 4 KiB page owned by an active arena slab.
            unsafe {
                core::ptr::write_bytes(page.host_base as *mut u8, 0, PAGE_SIZE_USIZE);
            }
            return Ok(page);
        }

        if let Some(slab) = self.slabs.last_mut()
            && slab.next_offset + PAGE_SIZE_USIZE <= slab.len
        {
            let off = slab.next_offset;
            slab.next_offset += PAGE_SIZE_USIZE;
            return Ok(PtPage {
                gpa: slab.gpa_base + off as u64,
                host_base: slab.host_base + off,
            });
        }

        let new_slot = alloc_slot()?;
        self.add_slab(vm_fd, new_slot)?;
        let slab = self.slabs.last_mut().expect("slab just pushed");
        let off = slab.next_offset;
        slab.next_offset += PAGE_SIZE_USIZE;
        Ok(PtPage {
            gpa: slab.gpa_base + off as u64,
            host_base: slab.host_base + off,
        })
    }

    fn free_page(&mut self, page: PtPage) {
        self.free_list.push(page);
    }

    fn gpa_to_host(&self, gpa: u64) -> Option<usize> {
        for slab in &self.slabs {
            if gpa >= slab.gpa_base && gpa < slab.gpa_base + slab.len as u64 {
                return Some(slab.host_base + (gpa - slab.gpa_base) as usize);
            }
        }
        None
    }

    fn contains_host_page(&self, table_host: usize) -> bool {
        table_host.is_multiple_of(PAGE_SIZE_USIZE)
            && self.slabs.iter().any(|slab| {
                table_host >= slab.host_base
                    && table_host.saturating_add(PAGE_SIZE_USIZE) <= slab.host_base + slab.len
            })
    }

    /// Borrow PTE slot `idx` (`0..512`) inside a 4 KiB page-table page owned by
    /// this arena, tying the returned reference's lifetime to `&self`.
    #[inline]
    fn pte_at(&self, table_host: usize, idx: usize) -> &AtomicU64 {
        debug_assert!(idx < 512);
        debug_assert!(self.contains_host_page(table_host));
        // SAFETY: `table_host` is a 4 KiB-aligned page-table page inside one of
        // `self.slabs`, live for at least `&self`, holding 512 naturally-aligned `AtomicU64`s.
        unsafe { &*((table_host as *const AtomicU64).add(idx)) }
    }

    #[inline]
    fn pte_load(&self, table_host: usize, idx: usize, order: Ordering) -> u64 {
        self.pte_at(table_host, idx).load(order)
    }

    #[inline]
    fn pte_store(&self, table_host: usize, idx: usize, val: u64, order: Ordering) {
        self.pte_at(table_host, idx).store(val, order);
    }

    #[inline]
    fn pte_swap(&self, table_host: usize, idx: usize, val: u64, order: Ordering) -> u64 {
        self.pte_at(table_host, idx).swap(val, order)
    }

    fn unmap_all_with_vm(&mut self, vm_fd: RawFd) {
        for slab in self.slabs.drain(..) {
            let clear = KvmUserspaceMemoryRegion {
                slot: slab.slot_id,
                flags: 0,
                guest_phys_addr: slab.gpa_base,
                memory_size: 0,
                userspace_addr: 0,
            };
            let _ = kvm_ioctl(
                vm_fd,
                KVM_SET_USER_MEMORY_REGION,
                (&raw const clear) as c_long,
            );
            unmap_ram(slab.host_base, slab.len);
        }
        self.free_list.clear();
    }
}

/// Build the shared supervisor-only kernel subtree mapped at `PML4[256]`
/// (`KERNEL_VA_BASE = 0xffff_8000_0000_0000`, covering all 2 MiB of Slot 0).
fn build_kernel_pt_subtree(arena: &mut PageTableArena, vm_fd: RawFd) -> Result<u64, PlatformError> {
    let dummy_slot = || Err(PlatformError::OutOfMemory);
    let pdpt = arena.alloc_page(vm_fd, dummy_slot)?;
    let pd = arena.alloc_page(vm_fd, dummy_slot)?;
    let pt = arena.alloc_page(vm_fd, dummy_slot)?;

    // Page 0: IDT (supervisor RO, NX)
    arena.pte_store(
        pt.host_base,
        0,
        SYS_RAM_GPA | PTE_PRESENT | PTE_ACCESSED | PTE_NX,
        Ordering::Release,
    );
    // Page 1: Ring-0 stubs (supervisor RX, non-writable)
    arena.pte_store(
        pt.host_base,
        1,
        (SYS_RAM_GPA + PAGE_SIZE) | PTE_PRESENT | PTE_ACCESSED,
        Ordering::Release,
    );
    // Pages 2..512: per-vCPU GDT + TSS + Ring-0 stack (supervisor RW, NX)
    for page_idx in SYS_RAM_FIRST_VCPU_PAGE..SYS_RAM_PAGES {
        let gpa = SYS_RAM_GPA + (page_idx as u64) * PAGE_SIZE;
        arena.pte_store(
            pt.host_base,
            page_idx,
            gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED | PTE_DIRTY | PTE_NX,
            Ordering::Release,
        );
    }

    // Supervisor-only intermediate entries (U/S = 0, NX = 0 so leaf controls NX).
    arena.pte_store(
        pd.host_base,
        0,
        pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED,
        Ordering::Release,
    );
    arena.pte_store(
        pdpt.host_base,
        0,
        pd.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED,
        Ordering::Release,
    );

    Ok(pdpt.gpa)
}

#[inline]
const fn build_leaf_pte(gpa: u64, prot: Prot, backing_writable: bool) -> u64 {
    let mut entry = (gpa & PTE_ADDR_MASK) | PTE_SW_MAPPED;
    if backing_writable {
        entry |= PTE_SW_BACKING_WRITABLE;
    }
    if prot.0 != 0 {
        entry |= PTE_PRESENT | PTE_USER;
        if prot.write() {
            entry |= PTE_WRITABLE;
        }
        if !prot.exec() {
            entry |= PTE_NX;
        }
    }
    entry
}

#[inline]
const fn build_huge_pde(gpa: u64, prot: Prot, backing_writable: bool) -> u64 {
    debug_assert!(gpa & (HUGE_PAGE_SIZE - 1) == 0);
    build_leaf_pte(gpa & PDE_HUGE_ADDR_MASK, prot, backing_writable) | PDE_PS
}

#[inline]
const fn is_huge_pde(pde: u64) -> bool {
    (pde & PDE_PS) != 0
}

/// Shared lock-free metadata for a guest address space used on `Platform::run`.
struct SpaceHandle {
    id: SpaceId,
    pml4_gpa: u64,
    tlb_gen: AtomicU64,
    alive: AtomicBool,
    /// Non-zero while an MM operation is performing a live present `2 MiB <-> 4 KiB`
    /// (`PS: 1 <-> 0`) page-size transition. `Platform::run` parks outside `KVM_RUN`
    /// while non-zero so no two vCPUs can simultaneously cache overlapping 2 MiB and
    /// 4 KiB TLB entries (x86-64 TLB multihit / AMD APM Vol. 2 §7.3.3 / Intel SDM Vol. 3A §4.10.2.3).
    quiescing: AtomicU32,
}

/// RAII guard that quiesces every vCPU executing in `space` before a present
/// `2 MiB <-> 4 KiB` (`PS: 1 <-> 0`) PDE page-size transition and advances
/// `tlb_gen` before releasing parked vCPUs so every vCPU flushes its TLB before
/// re-entering Ring 3.
struct SpaceQuiesceGuard {
    handle: Arc<SpaceHandle>,
}

impl SpaceQuiesceGuard {
    fn acquire(kvm: &KvmPlatform, space: SpaceId, handle: &Arc<SpaceHandle>) -> Self {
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

struct AddressSpace {
    handle: Arc<SpaceHandle>,
    pml4: PtPage,
}

// ---------------------------------------------------------------------------
// Guest backing memslots & dirty tracking reverse map
// ---------------------------------------------------------------------------

struct BackingSlot {
    slot_id: u32,
    region: RegionId,
    gpa_base: u64,
    /// `KvmPlatform`-owned VMA (`MAP_SHARED` for `SharedMemfd`, `MAP_PRIVATE | PROT_READ`
    /// for `PrivateFile`), independent of `LinuxHost`'s mapping so `Host::release_region()`
    /// can never leave KVM pointing at an unmapped/reused host VMA.
    owned_hva: usize,
    len: usize,
    writable: bool,
    dirty_logged: bool,
    /// Number of currently installed guest leaf PTEs (`PTE_PRESENT | PTE_SW_MAPPED`)
    /// pointing into this backing slot. Decremented only AFTER any required TLB
    /// shootdown finishes so reclaimed slots can never alias live guest TLBs.
    mapped_pages: u64,
    /// Keep the underlying backing file descriptor alive for the memslot's lifetime.
    _fd_guard: Option<Arc<HostOwnedFd>>,
}

struct MemSlots {
    slots: Vec<BackingSlot>,
    region_to_slot: HashMap<RegionId, usize>,
    /// Reverse index from KVM `slot_id` to `slots` index for O(1) dirty-ring translation.
    slot_id_to_idx: HashMap<u32, usize>,
    free_slot_ids: Vec<u32>,
    /// Reclaimed `dirty_logged` slot IDs held back until dirty rings are drained so
    /// a recycled `slot_id` can never misattribute a pre-reclaim dirty-ring entry.
    deferred_free_slot_ids: Vec<u32>,
    /// Fast lock-free mirror of `!deferred_free_slot_ids.is_empty()` shared with
    /// `KvmPlatform::take_dirty_ring` so clean passes avoid locking `memslots`.
    has_deferred_slot_ids: Arc<AtomicBool>,
    /// Sorted, coalesced free GPA ranges `[start, start + len)` from reclaimed slots.
    free_gpa_ranges: Vec<(u64, u64)>,
    next_slot_id: u32,
    next_backing_gpa: u64,
    max_memslots: u32,
    has_readonly_mem: bool,
    use_dirty_ring: bool,
}

impl MemSlots {
    fn new(
        max_memslots: u32,
        has_readonly_mem: bool,
        use_dirty_ring: bool,
        has_deferred_slot_ids: Arc<AtomicBool>,
    ) -> Self {
        Self {
            slots: Vec::new(),
            region_to_slot: HashMap::new(),
            slot_id_to_idx: HashMap::new(),
            free_slot_ids: Vec::new(),
            deferred_free_slot_ids: Vec::new(),
            has_deferred_slot_ids,
            free_gpa_ranges: Vec::new(),
            // Slot 0 = System RAM, Slot 1 = initial PT arena slab.
            next_slot_id: 2,
            next_backing_gpa: BACKING_GPA_START,
            max_memslots,
            has_readonly_mem,
            use_dirty_ring,
        }
    }

    fn region_for_dirty_slot(&self, slot_id: u32, registry: &BackingRegistry) -> Option<RegionId> {
        let &idx = self.slot_id_to_idx.get(&slot_id)?;
        let slot = &self.slots[idx];
        if !slot.dirty_logged {
            return None;
        }
        if slot.mapped_pages == 0 && registry.get(slot.region).is_none() {
            return None;
        }
        Some(slot.region)
    }

    fn take_deferred_slot_ids(&mut self) -> Vec<u32> {
        let taken = core::mem::take(&mut self.deferred_free_slot_ids);
        self.has_deferred_slot_ids.store(false, Ordering::Release);
        taken
    }

    fn restore_deferred_slot_ids(&mut self, mut ids: Vec<u32>) {
        if !ids.is_empty() {
            self.deferred_free_slot_ids.append(&mut ids);
            self.has_deferred_slot_ids.store(true, Ordering::Release);
        }
    }

    fn recycle_slot_ids(&mut self, mut ids: Vec<u32>) {
        self.free_slot_ids.append(&mut ids);
    }

    fn flush_deferred_slot_ids(&mut self) {
        self.free_slot_ids.append(&mut self.deferred_free_slot_ids);
        self.has_deferred_slot_ids.store(false, Ordering::Release);
    }

    fn alloc_slot_id(&mut self) -> Result<u32, PlatformError> {
        if let Some(recycled) = self.free_slot_ids.pop() {
            return Ok(recycled);
        }
        if self.next_slot_id >= self.max_memslots {
            return Err(PlatformError::OutOfMemory);
        }
        let id = self.next_slot_id;
        self.next_slot_id += 1;
        Ok(id)
    }

    fn alloc_gpa(&mut self, len: u64) -> Result<u64, PlatformError> {
        // Align backings of 2 MiB or larger to a 2 MiB GPA boundary so aligned
        // guest mappings can install 2 MiB leaf PDEs (`PDE_PS`) even after
        // smaller 4 KiB backings have already been registered.
        let align = if len >= HUGE_PAGE_SIZE {
            HUGE_PAGE_SIZE
        } else {
            PAGE_SIZE
        };
        for i in 0..self.free_gpa_ranges.len() {
            let (start, rlen) = self.free_gpa_ranges[i];
            let Some(aligned) = start.checked_next_multiple_of(align) else {
                continue;
            };
            let lead = aligned - start;
            if rlen >= lead && rlen - lead >= len {
                let trail_start = aligned + len;
                let trail_len = rlen - lead - len;
                self.free_gpa_ranges.remove(i);
                if lead > 0 {
                    self.free_gpa(start, lead);
                }
                if trail_len > 0 {
                    self.free_gpa(trail_start, trail_len);
                }
                return Ok(aligned);
            }
        }
        let aligned = self
            .next_backing_gpa
            .checked_next_multiple_of(align)
            .ok_or(PlatformError::OutOfMemory)?;
        let next_gpa = aligned.checked_add(len).ok_or(PlatformError::OutOfMemory)?;
        let lead = aligned - self.next_backing_gpa;
        self.next_backing_gpa = next_gpa;
        if lead > 0 {
            self.free_gpa(aligned - lead, lead);
        }
        Ok(aligned)
    }

    fn free_gpa(&mut self, start: u64, len: u64) {
        if len == 0 {
            return;
        }
        let pos = self.free_gpa_ranges.partition_point(|&(s, _)| s < start);
        self.free_gpa_ranges.insert(pos, (start, len));

        // Coalesce with following range if contiguous.
        if pos + 1 < self.free_gpa_ranges.len() {
            let (cur_s, cur_l) = self.free_gpa_ranges[pos];
            let (nxt_s, nxt_l) = self.free_gpa_ranges[pos + 1];
            if cur_s.checked_add(cur_l) == Some(nxt_s) {
                self.free_gpa_ranges[pos] = (cur_s, cur_l + nxt_l);
                self.free_gpa_ranges.remove(pos + 1);
            }
        }
        // Coalesce with preceding range if contiguous.
        if pos > 0 {
            let (prev_s, prev_l) = self.free_gpa_ranges[pos - 1];
            let (cur_s, cur_l) = self.free_gpa_ranges[pos];
            if prev_s.checked_add(prev_l) == Some(cur_s) {
                self.free_gpa_ranges[pos - 1] = (prev_s, prev_l + cur_l);
                self.free_gpa_ranges.remove(pos);
            }
        }
    }

    fn unregister_slot_in_kvm(vm_fd: RawFd, slot: &BackingSlot) {
        let clear = KvmUserspaceMemoryRegion {
            slot: slot.slot_id,
            flags: 0,
            guest_phys_addr: slot.gpa_base,
            memory_size: 0,
            userspace_addr: 0,
        };
        let _ = kvm_ioctl(
            vm_fd,
            KVM_SET_USER_MEMORY_REGION,
            (&raw const clear) as c_long,
        );
    }

    /// Reclaim any backing memslot that has zero installed guest PTEs AND has
    /// already been unregistered from [`BackingRegistry`] (`Host::release_region`
    /// or `unregister_source`), preventing unbounded memslot/GPA growth and
    /// stale dirty-log queries.
    fn reclaim_released_slots(&mut self, vm_fd: RawFd, registry: &BackingRegistry) {
        let mut removed_any = false;
        let mut i = 0usize;
        while i < self.slots.len() {
            let can_reclaim =
                self.slots[i].mapped_pages == 0 && registry.get(self.slots[i].region).is_none();
            if can_reclaim {
                let slot = self.slots.remove(i);
                Self::unregister_slot_in_kvm(vm_fd, &slot);
                unmap_ram(slot.owned_hva, slot.len);
                if self.use_dirty_ring && slot.dirty_logged {
                    self.deferred_free_slot_ids.push(slot.slot_id);
                    self.has_deferred_slot_ids.store(true, Ordering::Release);
                } else {
                    self.free_slot_ids.push(slot.slot_id);
                }
                self.free_gpa(slot.gpa_base, slot.len as u64);
                drop(slot._fd_guard);
                removed_any = true;
            } else {
                i += 1;
            }
        }
        if removed_any {
            self.region_to_slot.clear();
            self.slot_id_to_idx.clear();
            for (idx, slot) in self.slots.iter().enumerate() {
                self.region_to_slot.insert(slot.region, idx);
                self.slot_id_to_idx.insert(slot.slot_id, idx);
            }
        }
    }

    fn release_page_counts(
        &mut self,
        vm_fd: RawFd,
        registry: &BackingRegistry,
        counts: &HashMap<u32, u64>,
    ) {
        for (&slot_id, &count) in counts {
            if let Some(slot) = self.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                slot.mapped_pages = slot.mapped_pages.saturating_sub(count);
            }
        }
        self.reclaim_released_slots(vm_fd, registry);
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_backing_and_pin(
        &mut self,
        vm_fd: RawFd,
        registry: &BackingRegistry,
        region: RegionId,
        entry: BackingEntry,
        fd_guard: Option<Arc<HostOwnedFd>>,
        aligned_len: usize,
        writable: bool,
        dirty_tracking: bool,
        add_pages: u64,
    ) -> Result<(u32, u64, bool), PlatformError> {
        if let Some(&idx) = self.region_to_slot.get(&region) {
            let slot = &mut self.slots[idx];
            slot.mapped_pages = slot.mapped_pages.saturating_add(add_pages);
            return Ok((slot.slot_id, slot.gpa_base, slot.writable));
        }

        // Reclaim any unmapped, host-released slots before consuming a new memslot/GPA.
        self.reclaim_released_slots(vm_fd, registry);

        let file_off =
            i64::try_from(entry.fd_offset).map_err(|_| PlatformError::InvalidArgument)?;
        let (mmap_prot, mmap_flags) = if writable {
            (PROT_READ | PROT_WRITE, MAP_SHARED)
        } else {
            (PROT_READ, MAP_PRIVATE)
        };

        // Always create a `KvmPlatform`-owned VMA from `entry.fd` so `Host::release_region()`
        // unmapping `entry.base` can never leave a KVM memslot referencing a dangling HVA.
        // SAFETY: `entry.fd` is an open backing fd guarded by `fd_guard`, `aligned_len > 0`
        // is page-aligned, and `file_off` is page-aligned and non-negative.
        let ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                aligned_len,
                mmap_prot,
                mmap_flags,
                entry.fd,
                file_off,
            )
        };
        if ptr == MAP_FAILED {
            return Err(errno_to_platform_error(last_errno()));
        }
        let owned_hva = ptr as usize;

        let slot_id = match self.alloc_slot_id() {
            Ok(id) => id,
            Err(e) => {
                unmap_ram(owned_hva, aligned_len);
                return Err(e);
            }
        };

        let gpa_base = match self.alloc_gpa(aligned_len as u64) {
            Ok(gpa) => gpa,
            Err(e) => {
                self.free_slot_ids.push(slot_id);
                unmap_ram(owned_hva, aligned_len);
                return Err(e);
            }
        };

        let dirty_logged = writable && dirty_tracking;
        let mut flags = 0u32;
        if !writable && self.has_readonly_mem {
            flags |= KVM_MEM_READONLY;
        }
        if dirty_logged {
            flags |= KVM_MEM_LOG_DIRTY_PAGES;
        }

        let mem = KvmUserspaceMemoryRegion {
            slot: slot_id,
            flags,
            guest_phys_addr: gpa_base,
            memory_size: aligned_len as u64,
            userspace_addr: owned_hva as u64,
        };
        if let Err(err) = kvm_ioctl(
            vm_fd,
            KVM_SET_USER_MEMORY_REGION,
            (&raw const mem) as c_long,
        ) {
            self.free_gpa(gpa_base, aligned_len as u64);
            self.free_slot_ids.push(slot_id);
            unmap_ram(owned_hva, aligned_len);
            return Err(errno_to_platform_error(err));
        }

        let idx = self.slots.len();
        self.slots.push(BackingSlot {
            slot_id,
            region,
            gpa_base,
            owned_hva,
            len: aligned_len,
            writable,
            dirty_logged,
            mapped_pages: add_pages,
            _fd_guard: fd_guard,
        });
        self.region_to_slot.insert(region, idx);
        self.slot_id_to_idx.insert(slot_id, idx);
        Ok((slot_id, gpa_base, writable))
    }

    fn unmap_all_with_vm(&mut self, vm_fd: RawFd) {
        for slot in self.slots.drain(..) {
            Self::unregister_slot_in_kvm(vm_fd, &slot);
            unmap_ram(slot.owned_hva, slot.len);
            drop(slot._fd_guard);
        }
        self.region_to_slot.clear();
        self.slot_id_to_idx.clear();
        self.free_slot_ids.clear();
        self.deferred_free_slot_ids.clear();
        self.has_deferred_slot_ids.store(false, Ordering::Release);
        self.free_gpa_ranges.clear();
    }
}

/// Accumulates removed leaf PTE counts per KVM backing `slot_id` with a single-entry
/// range cache so bulk unmaps/remaps avoid repeated `memslots.read()` lock acquisitions.
struct SlotCountAcc<'a> {
    memslots: &'a RwLock<MemSlots>,
    cached: Option<(u64, u64, u32)>,
    counts: HashMap<u32, u64>,
}

impl<'a> SlotCountAcc<'a> {
    fn new(memslots: &'a RwLock<MemSlots>) -> Self {
        Self {
            memslots,
            cached: None,
            counts: HashMap::new(),
        }
    }

    fn record_gpa(&mut self, gpa: u64) {
        self.record_gpa_pages(gpa, 1);
    }

    fn record_gpa_pages(&mut self, gpa: u64, pages: u64) {
        if let Some((start, end, sid)) = self.cached
            && gpa >= start
            && gpa < end
        {
            *self.counts.entry(sid).or_insert(0) += pages;
            return;
        }
        let ms = self
            .memslots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = ms
            .slots
            .iter()
            .find(|s| gpa >= s.gpa_base && gpa < s.gpa_base + s.len as u64)
        {
            self.cached = Some((slot.gpa_base, slot.gpa_base + slot.len as u64, slot.slot_id));
            *self.counts.entry(slot.slot_id).or_insert(0) += pages;
        }
    }
}

// ---------------------------------------------------------------------------
// Per-vCPU state (lock-free notify block + execution mutex)
// ---------------------------------------------------------------------------

struct VcpuNotify {
    /// Active `SpaceId.0` while inside `KVM_RUN` (`0` when outside guest mode).
    active_space: AtomicU64,
    /// Address-space `tlb_gen` observed by the vCPU prior to entering `KVM_RUN`.
    running_tlb_gen: AtomicU64,
    /// Host Linux TID currently executing `KVM_RUN` (`0` when idle).
    run_tid: AtomicI32,
    /// Latched cross-thread `Platform::kick` request.
    kick_pending: AtomicBool,
    /// Internal TLB shootdown request (does not surface `Exit::Kicked`).
    shootdown_pending: AtomicBool,
    /// Set to `true` once `destroy_vcpu` begins draining this vCPU.
    destroyed: AtomicBool,
    /// Owned `mmap` of `struct kvm_run`, kept mapped for `Arc<VcpuNotify>`'s full
    /// lifetime so `kick()` / `shootdown_space()` can never use-after-`munmap`.
    run: RunPage,
}

impl VcpuNotify {
    #[inline]
    fn immediate_exit_atomic(&self) -> &AtomicU8 {
        self.run.immediate_exit()
    }
}

struct VcpuExecState {
    /// True iff hardware RIP currently sits at `LSTAR_SYSRET_VA` (`sysretq`) in Ring 0.
    at_sysret_stub: bool,
    /// True iff hardware CS is Ring 0 after an IDT exception exit (so `iretq` returns
    /// directly to Ring 3 without `KVM_SYNC_X86_SREGS` when `CR3` and segments match).
    at_ring0_exc: bool,
    /// True iff hardware `CS/SS/DS/ES` are already configured for Ring 3.
    sregs_ring3_synced: bool,
    /// True whenever the vCPU may have run since `MSR_KERNEL_GS_BASE` was last known to hold `vcpu_scratch_va`.
    kernel_gs_base_unsettled: bool,
    cached_space: Option<Arc<SpaceHandle>>,
    loaded_space: Option<SpaceId>,
    loaded_tlb_gen: u64,
    /// Cached hardware `ds`/`es`/`fs`/`gs` selectors and `fs`/`gs` bases, refreshed on every exit.
    loaded_fs_base: u64,
    loaded_gs_base: u64,
    loaded_ds_sel: u16,
    loaded_es_sel: u16,
    loaded_fs_sel: u16,
    loaded_gs_sel: u16,
    base_sregs: KvmSregs,
}

struct Vcpu {
    fd: OwnedFd,
    sys_page_idx: usize,
    xcr0: u64,
    notify: Arc<VcpuNotify>,
    dirty_ring: Option<VcpuDirtyRing>,
    exec: Mutex<VcpuExecState>,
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
    fn exit_reason(&self) -> u32 {
        self.notify.run.exit_reason()
    }

    #[inline]
    fn io_port(&self) -> u16 {
        // SAFETY: `kvm_run_base` holds a valid `struct kvm_run` with `exit_reason == KVM_EXIT_IO`.
        unsafe {
            core::ptr::read_volatile((self.kvm_run_base() + KVM_RUN_OFF_IO_PORT) as *const u16)
        }
    }

    #[inline]
    fn set_valid_regs(&self, bits: u64) {
        // SAFETY: Caller verified `has_sync_regs` and `kvm_run_size >= KVM_RUN_MIN_SYNC_MMAP_SIZE`.
        unsafe {
            core::ptr::write_volatile(
                (self.kvm_run_base() + KVM_RUN_OFF_VALID_REGS) as *mut u64,
                bits,
            );
        }
    }

    #[inline]
    fn dirty_regs(&self) -> u64 {
        // SAFETY: Caller verified `has_sync_regs`.
        unsafe {
            core::ptr::read_volatile((self.kvm_run_base() + KVM_RUN_OFF_DIRTY_REGS) as *const u64)
        }
    }

    #[inline]
    fn set_dirty_regs(&self, bits: u64) {
        // SAFETY: Caller verified `has_sync_regs`.
        unsafe {
            core::ptr::write_volatile(
                (self.kvm_run_base() + KVM_RUN_OFF_DIRTY_REGS) as *mut u64,
                bits,
            );
        }
    }

    #[inline]
    fn read_sync_regs(&self) -> KvmRegs {
        // SAFETY: Caller verified `has_sync_regs` and `KVM_RUN` populated `s.regs.regs`.
        unsafe { core::ptr::read((self.kvm_run_base() + KVM_RUN_OFF_SYNC_REGS) as *const KvmRegs) }
    }

    #[inline]
    fn write_sync_regs(&self, regs: &KvmRegs) {
        // SAFETY: Caller verified `has_sync_regs` and holds `exec` mutex.
        unsafe {
            core::ptr::write(
                (self.kvm_run_base() + KVM_RUN_OFF_SYNC_REGS) as *mut KvmRegs,
                *regs,
            );
        }
    }

    #[inline]
    fn write_sync_sregs(&self, sregs: &KvmSregs) {
        // SAFETY: Caller verified `has_sync_regs` and holds `exec` mutex.
        unsafe {
            core::ptr::write(
                (self.kvm_run_base() + KVM_RUN_OFF_SYNC_SREGS) as *mut KvmSregs,
                *sregs,
            );
        }
    }

    fn ioctl_get_regs(&self) -> Result<KvmRegs, PlatformError> {
        let mut regs = KvmRegs::default();
        kvm_ioctl(self.fd.as_raw_fd(), KVM_GET_REGS, (&raw mut regs) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(regs)
    }

    fn ioctl_set_regs(&self, regs: &KvmRegs) -> Result<(), PlatformError> {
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
    fn take_queued_exception(&self) -> Result<Option<(u8, u64)>, PlatformError> {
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

    fn ioctl_get_sregs(&self) -> Result<KvmSregs, PlatformError> {
        let mut sregs = KvmSregs::default();
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_GET_SREGS,
            (&raw mut sregs) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(sregs)
    }

    fn ioctl_set_sregs(&self, sregs: &KvmSregs) -> Result<(), PlatformError> {
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_SET_SREGS,
            (sregs as *const KvmSregs) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    fn ioctl_get_msr(&self, index: u32) -> Result<u64, PlatformError> {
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

    fn ioctl_set_msr(&self, index: u32, data: u64) -> Result<(), PlatformError> {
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

// ---------------------------------------------------------------------------
// KvmPlatform
// ---------------------------------------------------------------------------

struct SpaceTable {
    spaces: HashMap<SpaceId, AddressSpace>,
    arena: PageTableArena,
    next_space_id: u64,
}

struct VcpuTable {
    vcpus: HashMap<VcpuId, Arc<Vcpu>>,
    free_sys_pages: Vec<usize>,
    next_sys_page: usize,
    next_vcpu_id: u32,
    next_kvm_vcpu_idx: u32,
}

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
/// Host threads executing [`Platform::run`] must keep `SIGUSR1` unblocked so
/// cross-thread `kick` and TLB shootdowns interrupt `KVM_RUN` promptly.
///
/// Lock hierarchy (outermost to innermost, never inverted):
/// `vcpu.exec` -> `vcpu_table` -> `memslots` -> `vcpu.dirty_ring.fetch_index` -> `pending_dirty`.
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

fn unregister_sys_ram_slot(vm_raw: RawFd) {
    let clear_sys = KvmUserspaceMemoryRegion {
        slot: SYS_RAM_SLOT_ID,
        flags: 0,
        guest_phys_addr: SYS_RAM_GPA,
        memory_size: 0,
        userspace_addr: 0,
    };
    let _ = kvm_ioctl(
        vm_raw,
        KVM_SET_USER_MEMORY_REGION,
        (&raw const clear_sys) as c_long,
    );
}

// ---------------------------------------------------------------------------
// Helper conversions (registers, FP state, exceptions, dirty bitmaps)
// ---------------------------------------------------------------------------

#[inline]
const fn is_canonical_addr(addr: u64) -> bool {
    addr < CANONICAL_USER_MAX || addr >= KERNEL_VA_BASE
}

#[inline]
const fn sanitize_user_rflags(rflags: u64) -> u64 {
    (rflags & USER_RFLAGS_MASK) | eflags::FIXED | eflags::IF
}

#[inline]
const fn exception_has_error_code(vec: u8) -> bool {
    matches!(vec, 8 | 10 | 11 | 12 | 13 | 14 | 17)
}

#[inline]
fn user_regs_to_kvm_regs(regs: &Regs, rip: u64, rflags: u64) -> KvmRegs {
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
fn copy_gprs_from_kvm(regs: &mut Regs, kvm: &KvmRegs) {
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
fn sync_segments_from_sregs(exec: &mut VcpuExecState, sregs: &KvmSregs) {
    exec.loaded_fs_base = sregs.fs.base;
    exec.loaded_gs_base = sregs.gs.base;
    exec.loaded_ds_sel = sregs.ds.selector;
    exec.loaded_es_sel = sregs.es.selector;
    exec.loaded_fs_sel = sregs.fs.selector;
    exec.loaded_gs_sel = sregs.gs.selector;
}

#[inline]
fn sync_segments_from_scratch(exec: &mut VcpuExecState, page_host: usize) {
    exec.loaded_fs_base = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_FS_BASE);
    exec.loaded_gs_base = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_GS_BASE);
    let sels = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_DS_SEL);
    exec.loaded_ds_sel = sels as u16;
    exec.loaded_es_sel = (sels >> 16) as u16;
    exec.loaded_fs_sel = (sels >> 32) as u16;
    exec.loaded_gs_sel = (sels >> 48) as u16;
}

#[inline]
fn copy_segments_from_exec(regs: &mut Regs, exec: &VcpuExecState) {
    regs.fs_base = exec.loaded_fs_base;
    regs.gs_base = exec.loaded_gs_base;
    regs.ds = exec.loaded_ds_sel as u64;
    regs.es = exec.loaded_es_sel as u64;
    regs.fs = exec.loaded_fs_sel as u64;
    regs.gs = exec.loaded_gs_sel as u64;
}

#[inline]
fn populate_syscall_regs(regs: &mut Regs, kvm: &KvmRegs, exec: &VcpuExecState) {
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

fn write_fp_bytes_to_vcpu(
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

fn read_fp_bytes_from_vcpu(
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

fn validate_guest_range(at: GuestRange) -> Result<(), PlatformError> {
    if at.len == 0 || !at.is_page_aligned(PAGE_SIZE) || at.end().is_none() {
        return Err(PlatformError::InvalidAddress);
    }
    let in_user = X86_64_LAYOUT.is_user_mappable(at.start, at.len);
    let is_fixed_page = at.len == PAGE_SIZE
        && (at.start == X86_64_LAYOUT.sigreturn_trampoline_page
            || at.start == crate::vdso::x86_64::X86_64_VVAR_PAGE
            || at.start == crate::vdso::x86_64::X86_64_VDSO_PAGE);
    if !in_user && !is_fixed_page {
        return Err(PlatformError::InvalidAddress);
    }
    Ok(())
}

fn append_coalesced_dirty_ranges(
    region: RegionId,
    num_pages: usize,
    bitmap: &[u64],
    out: &mut Vec<DirtyRange>,
) {
    let mut run_start: Option<u64> = None;
    let mut run_count: u64 = 0;

    for (word_idx, &word_val) in bitmap.iter().enumerate() {
        if word_val == 0 {
            if let Some(start) = run_start.take() {
                out.push(DirtyRange {
                    region,
                    page_offset: start,
                    page_count: run_count,
                });
                run_count = 0;
            }
            continue;
        }
        let base_page = word_idx * 64;
        if base_page >= num_pages {
            break;
        }
        let limit = (num_pages - base_page).min(64);
        let mut bits = word_val;
        if limit < 64 {
            bits &= (1u64 << limit) - 1;
        }
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            let page = (base_page + bit) as u64;
            bits &= bits - 1;

            match run_start {
                Some(start) if start + run_count == page => {
                    run_count += 1;
                }
                Some(start) => {
                    out.push(DirtyRange {
                        region,
                        page_offset: start,
                        page_count: run_count,
                    });
                    run_start = Some(page);
                    run_count = 1;
                }
                None => {
                    run_start = Some(page);
                    run_count = 1;
                }
            }
        }
    }

    if let Some(start) = run_start {
        out.push(DirtyRange {
            region,
            page_offset: start,
            page_count: run_count,
        });
    }
}

fn coalesce_dirty_pages(mut pages: Vec<(RegionId, u64)>) -> Vec<DirtyRange> {
    if pages.is_empty() {
        return Vec::new();
    }
    pages.sort_unstable_by_key(|&(region, page)| (region.0, page));
    pages.dedup();
    let mut ranges = Vec::new();
    let mut cur_region = pages[0].0;
    let mut cur_start = pages[0].1;
    let mut cur_count = 1u64;
    for &(region, page) in &pages[1..] {
        if region == cur_region && page == cur_start + cur_count {
            cur_count += 1;
        } else {
            ranges.push(DirtyRange {
                region: cur_region,
                page_offset: cur_start,
                page_count: cur_count,
            });
            cur_region = region;
            cur_start = page;
            cur_count = 1;
        }
    }
    ranges.push(DirtyRange {
        region: cur_region,
        page_offset: cur_start,
        page_count: cur_count,
    });
    ranges
}

/// Walk `PML4 -> PDPT -> PD` allocating missing intermediate tables.
fn ensure_pd_for_va<F>(
    arena: &mut PageTableArena,
    vm_fd: RawFd,
    pml4_host: usize,
    va: u64,
    alloc_slot: &mut F,
) -> Result<usize, PlatformError>
where
    F: FnMut() -> Result<u32, PlatformError>,
{
    let indices = [((va >> 39) & 0x1ff) as usize, ((va >> 30) & 0x1ff) as usize];
    let mut table_host = pml4_host;
    for idx in indices {
        let entry = arena.pte_load(table_host, idx, Ordering::Acquire);
        if (entry & PTE_PRESENT) != 0 {
            let child_gpa = entry & PTE_ADDR_MASK;
            table_host = arena
                .gpa_to_host(child_gpa)
                .ok_or(PlatformError::Backend(EFAULT))?;
        } else {
            let child = arena.alloc_page(vm_fd, &mut *alloc_slot)?;
            let new_entry = child.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
            arena.pte_store(table_host, idx, new_entry, Ordering::Release);
            table_host = child.host_base;
        }
    }
    Ok(table_host)
}

/// Walk `PML4 -> PDPT -> PD` without allocating missing intermediate tables.
fn find_pd_for_va(arena: &PageTableArena, pml4_host: usize, va: u64) -> Option<usize> {
    let indices = [((va >> 39) & 0x1ff) as usize, ((va >> 30) & 0x1ff) as usize];
    let mut table_host = pml4_host;
    for idx in indices {
        let entry = arena.pte_load(table_host, idx, Ordering::Acquire);
        if (entry & PTE_PRESENT) == 0 {
            return None;
        }
        table_host = arena.gpa_to_host(entry & PTE_ADDR_MASK)?;
    }
    Some(table_host)
}

/// Allocate and populate a 4 KiB PT page containing 512 equivalent 4 KiB leaf PTEs
/// derived from the 2 MiB leaf PDE `pde`, WITHOUT yet publishing it to `PD[pd_idx]`.
///
/// Callers apply their target sub-range update to the returned [`PtPage`] and then
/// publish `pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER` into `PD[pd_idx]` with
/// `Ordering::Release`. When `(pde & PTE_PRESENT) != 0`, callers MUST hold a
/// [`SpaceQuiesceGuard`] before publishing so no vCPU can observe a live `PS: 1 -> 0`
/// transition and incur an x86-64 TLB multihit.
fn prepare_split_huge_pde<F>(
    arena: &mut PageTableArena,
    vm_fd: RawFd,
    pde: u64,
    alloc_slot: &mut F,
) -> Result<PtPage, PlatformError>
where
    F: FnMut() -> Result<u32, PlatformError>,
{
    debug_assert!(is_huge_pde(pde));
    let pt = arena.alloc_page(vm_fd, &mut *alloc_slot)?;
    let base_gpa = pde & PDE_HUGE_ADDR_MASK;
    let leaf_flags = pde & LEAF_PRESERVE_MASK;
    for i in 0..512usize {
        let page_gpa = base_gpa + (i as u64) * PAGE_SIZE;
        arena.pte_store(pt.host_base, i, page_gpa | leaf_flags, Ordering::Relaxed);
    }
    Ok(pt)
}

/// Record every mapped leaf PTE GPA inside a displaced 4 KiB PT page into `slot_acc`.
fn retire_pt_entries(arena: &PageTableArena, pt_host: usize, slot_acc: &mut SlotCountAcc<'_>) {
    for pt_i in 0..512usize {
        let pte = arena.pte_load(pt_host, pt_i, Ordering::Relaxed);
        if (pte & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
            slot_acc.record_gpa(pte & PTE_ADDR_MASK);
        }
    }
}

/// Recycle all user page-table pages under `PML4[0..256]` plus the PML4 itself,
/// recording every mapped leaf PTE / 2 MiB leaf PDE GPA into `slot_acc` so backing
/// memslots can drop their page refcounts and be reclaimed once released from
/// [`BackingRegistry`]. Leaves the shared supervisor kernel subtree at `PML4[256]`
/// untouched.
fn free_user_page_tables(
    arena: &mut PageTableArena,
    pml4: PtPage,
    slot_acc: &mut SlotCountAcc<'_>,
) {
    for pml4_i in 0..KERNEL_PML4_INDEX {
        let pml4e = arena.pte_load(pml4.host_base, pml4_i, Ordering::Relaxed);
        if (pml4e & PTE_PRESENT) == 0 {
            continue;
        }
        let pdpt_gpa = pml4e & PTE_ADDR_MASK;
        let Some(pdpt_host) = arena.gpa_to_host(pdpt_gpa) else {
            continue;
        };
        for pdpt_i in 0..512 {
            let pdpte = arena.pte_load(pdpt_host, pdpt_i, Ordering::Relaxed);
            if (pdpte & PTE_PRESENT) == 0 {
                continue;
            }
            let pd_gpa = pdpte & PTE_ADDR_MASK;
            let Some(pd_host) = arena.gpa_to_host(pd_gpa) else {
                continue;
            };
            for pd_i in 0..512 {
                let pde = arena.pte_load(pd_host, pd_i, Ordering::Relaxed);
                if is_huge_pde(pde) {
                    if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                        slot_acc.record_gpa_pages(pde & PDE_HUGE_ADDR_MASK, HUGE_PAGE_PAGES);
                    }
                    continue;
                }
                if (pde & PTE_PRESENT) == 0 {
                    continue;
                }
                let pt_gpa = pde & PTE_ADDR_MASK;
                if let Some(pt_host) = arena.gpa_to_host(pt_gpa) {
                    retire_pt_entries(arena, pt_host, slot_acc);
                    arena.free_page(PtPage {
                        gpa: pt_gpa,
                        host_base: pt_host,
                    });
                }
            }
            arena.free_page(PtPage {
                gpa: pd_gpa,
                host_base: pd_host,
            });
        }
        arena.free_page(PtPage {
            gpa: pdpt_gpa,
            host_base: pdpt_host,
        });
    }
    arena.free_page(pml4);
}

/// Snapshot of user guest page-table structure for a single [`SpaceId`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct KvmPageTableStats {
    /// Number of installed 2 MiB leaf PDEs (`PDE_PS`, present or `Prot::NONE`).
    pub huge_pdes: usize,
    /// Number of installed 4 KiB leaf PTEs (present or `Prot::NONE`).
    pub small_ptes: usize,
    /// Total 4 KiB guest page-table pages owned by this space (`PML4` + `PDPT` + `PD` + `PT`).
    pub pt_pages: usize,
}

fn collect_user_pt_stats(arena: &PageTableArena, pml4: PtPage) -> KvmPageTableStats {
    let mut stats = KvmPageTableStats {
        huge_pdes: 0,
        small_ptes: 0,
        pt_pages: 1, // PML4
    };
    for pml4_i in 0..KERNEL_PML4_INDEX {
        let pml4e = arena.pte_load(pml4.host_base, pml4_i, Ordering::Acquire);
        if (pml4e & PTE_PRESENT) == 0 {
            continue;
        }
        let Some(pdpt_host) = arena.gpa_to_host(pml4e & PTE_ADDR_MASK) else {
            continue;
        };
        stats.pt_pages += 1;
        for pdpt_i in 0..512 {
            let pdpte = arena.pte_load(pdpt_host, pdpt_i, Ordering::Acquire);
            if (pdpte & PTE_PRESENT) == 0 {
                continue;
            }
            let Some(pd_host) = arena.gpa_to_host(pdpte & PTE_ADDR_MASK) else {
                continue;
            };
            stats.pt_pages += 1;
            for pd_i in 0..512 {
                let pde = arena.pte_load(pd_host, pd_i, Ordering::Acquire);
                if is_huge_pde(pde) {
                    if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                        stats.huge_pdes += 1;
                    }
                    continue;
                }
                if (pde & PTE_PRESENT) == 0 {
                    continue;
                }
                if let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK) {
                    stats.pt_pages += 1;
                    for pt_i in 0..512 {
                        let pte = arena.pte_load(pt_host, pt_i, Ordering::Acquire);
                        if (pte & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            stats.small_ptes += 1;
                        }
                    }
                }
            }
        }
    }
    stats
}

// ---------------------------------------------------------------------------
// KvmPlatform construction & internal helpers
// ---------------------------------------------------------------------------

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
            KvmDirtyMode::Auto | KvmDirtyMode::DirtyRing => {
                let enabled = vm.enable_dirty_ring();
                match (enabled, requested_dirty_mode) {
                    (Some(ring_bytes), _) => (KvmDirtyMode::DirtyRing, ring_bytes),
                    (None, KvmDirtyMode::DirtyRing) => return Err(PlatformError::Unsupported),
                    (None, KvmDirtyMode::Auto) => (KvmDirtyMode::LegacyBitmap, 0),
                    (None, KvmDirtyMode::LegacyBitmap) => unreachable!(),
                }
            }
        };

        // Install the process-wide `SIGUSR1` kick handler only AFTER `/dev/kvm`,
        // required capabilities, and `KVM_CREATE_VM` succeed so `Unsupported`
        // leaves zero process-wide side effects.
        ensure_kick_signal_handler()?;

        // Configure legacy VMX TSS and identity-map addresses inside the reserved
        // x86 MMIO hole below 4 GiB (required on Intel VMX; benign on AMD SVM).
        let _ = kvm_ioctl(vm.as_raw_fd(), KVM_SET_TSS_ADDR, KVM_TSS_GPA as c_long);
        let id_map_gpa = KVM_IDENTITY_MAP_GPA;
        let _ = kvm_ioctl(
            vm.as_raw_fd(),
            KVM_SET_IDENTITY_MAP_ADDR,
            (&raw const id_map_gpa) as c_long,
        );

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
    /// [`VcpuConfig::cpu_features`].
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

    /// Drain a single vCPU's dirty ring into `self.pending_dirty` (translating
    /// `(slot_id, page_offset)` -> `(RegionId, page_offset)` under `memslots.read()`)
    /// and reset dirty rings in KVM.
    ///
    /// When `force_reset` is `true` (used on `KVM_EXIT_DIRTY_RING_FULL`), calls
    /// `KVM_RESET_DIRTY_RINGS` even if another thread (`take_dirty`) already marked
    /// this ring's entries `RESET` and has not yet issued the VM reset ioctl.
    fn drain_vcpu_dirty_ring(&self, vcpu: &Vcpu, force_reset: bool) -> Result<(), PlatformError> {
        let Some(ref ring) = vcpu.dirty_ring else {
            return Ok(());
        };
        let mut local = Vec::new();
        let (harvested, epoch) = {
            let ms = self
                .memslots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tracking = self.dirty_tracking.load(Ordering::Acquire);
            let epoch = self.dirty_epoch.load(Ordering::Acquire);
            let n = ring.harvest(|slot_id, offset| {
                if tracking && let Some(region) = ms.region_for_dirty_slot(slot_id, &self.registry)
                {
                    local.push((region, offset));
                }
            });
            (n, epoch)
        };
        if !local.is_empty() {
            let mut pending = self
                .pending_dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Re-check both `dirty_tracking` and `dirty_epoch` under `pending_dirty.lock()`
            // so a concurrent `set_dirty_tracking(false)` (even followed immediately by
            // `set_dirty_tracking(true)`) can never receive stale entries from an older window.
            if self.dirty_tracking.load(Ordering::Acquire)
                && self.dirty_epoch.load(Ordering::Acquire) == epoch
            {
                pending.extend(local);
            }
        }
        if (harvested > 0 || force_reset)
            && let Err(err) = reset_dirty_rings(self.vm.as_raw_fd())
        {
            self.dirty_ring_unknown.store(true, Ordering::Release);
            return Err(errno_to_platform_error(err));
        }
        Ok(())
    }

    /// Drain and discard all live vCPUs' dirty rings and clear `pending_dirty`
    /// (called after `set_dirty_tracking(false)` turns off `KVM_MEM_LOG_DIRTY_PAGES`).
    fn discard_all_dirty_rings(&self) {
        if self.dirty_mode != KvmDirtyMode::DirtyRing {
            return;
        }
        // Taken, not read: a failure recorded after this point must survive this call.
        let unknown = self.dirty_ring_unknown.swap(false, Ordering::AcqRel);
        let mut harvested = 0usize;
        {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for vcpu in vt.vcpus.values() {
                if let Some(ref ring) = vcpu.dirty_ring {
                    harvested += ring.harvest(|_, _| {});
                }
            }
        }
        if (harvested > 0 || unknown) && reset_dirty_rings(self.vm.as_raw_fd()).is_err() {
            self.dirty_ring_unknown.store(true, Ordering::Release);
        }
        let mut pending = self
            .pending_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.clear();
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
    fn handle_async_exit(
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
                guest_regs.rax = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_RAX);
                guest_regs.rcx = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_RCX);
                guest_regs.rdx = read_u64_le(page_host, VCPU_SCRATCH_OFFSET + SCRATCH_OFF_RDX);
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
            if kvm_regs.rip <= TLB_FLUSH_STUB_VA + TLB_FLUSH_POP_RAX_OFF {
                regs.rax = read_u64_le(page_host, PAGE_SIZE_USIZE - 48);
            }
            regs.rip = read_u64_le(page_host, PAGE_SIZE_USIZE - 40);
            regs.cs = read_u64_le(page_host, PAGE_SIZE_USIZE - 32);
            regs.eflags = read_u64_le(page_host, PAGE_SIZE_USIZE - 24);
            regs.rsp = read_u64_le(page_host, PAGE_SIZE_USIZE - 16);
            regs.ss = read_u64_le(page_host, PAGE_SIZE_USIZE - 8);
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
}

// ---------------------------------------------------------------------------
// Platform trait implementation
// ---------------------------------------------------------------------------

impl Platform for KvmPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: true,
            native_dirty_tracking: true,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: self.xsave.layout(),
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let mut st = self
            .space_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let vm_raw = self.vm.as_raw_fd();
        let pml4 = st.arena.alloc_page(vm_raw, || {
            self.memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .alloc_slot_id()
        })?;

        // Install the shared supervisor-only kernel subtree at `PML4[256]` (`U/S = 0`).
        st.arena.pte_store(
            pml4.host_base,
            KERNEL_PML4_INDEX,
            self.kernel_pdpt_gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED,
            Ordering::Release,
        );

        let id = SpaceId(st.next_space_id);
        st.next_space_id = st
            .next_space_id
            .checked_add(1)
            .ok_or(PlatformError::OutOfMemory)?;
        let handle = Arc::new(SpaceHandle {
            id,
            pml4_gpa: pml4.gpa,
            tlb_gen: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            quiescing: AtomicU32::new(0),
        });
        st.spaces.insert(id, AddressSpace { handle, pml4 });
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = st
                .spaces
                .remove(&space)
                .ok_or(PlatformError::InvalidArgument)?;
            removed.handle.alive.store(false, Ordering::SeqCst);
            removed.handle.tlb_gen.fetch_add(1, Ordering::SeqCst);
            removed
        };

        // Drain every vCPU currently running in `space` before recycling any
        // page-table page back into the arena free list.
        self.shootdown_space(space, u64::MAX);

        let counts = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut slot_acc = SlotCountAcc::new(&self.memslots);
            free_user_page_tables(&mut st.arena, removed.pml4, &mut slot_acc);
            slot_acc.counts
        };

        if !counts.is_empty() {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.release_page_counts(self.vm.as_raw_fd(), &self.registry, &counts);
        }
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        // Reserve a per-vCPU Slot-0 page and KVM vCPU index up front.
        let (sys_page_idx, kvm_vcpu_idx) = {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let page_idx = if let Some(recycled) = vt.free_sys_pages.pop() {
                recycled
            } else if vt.next_sys_page < SYS_RAM_PAGES {
                let idx = vt.next_sys_page;
                vt.next_sys_page += 1;
                idx
            } else {
                return Err(PlatformError::OutOfMemory);
            };
            let idx = vt.next_kvm_vcpu_idx;
            vt.next_kvm_vcpu_idx = vt
                .next_kvm_vcpu_idx
                .checked_add(1)
                .ok_or(PlatformError::OutOfMemory)?;
            (page_idx, idx)
        };

        let release_page = || {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.free_sys_pages.push(sys_page_idx);
        };

        let vcpu_fd = match self.vm.create_vcpu(kvm_vcpu_idx) {
            Ok(fd) => fd,
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        };

        // Map `struct kvm_run` shared page(s) and immediately hand ownership to
        // `VcpuNotify` so every error path and concurrent `kick`/`shootdown`
        // keeps the mapping live and unmaps it deterministically on `Drop`.
        let run = match RunPage::map(vcpu_fd.as_raw_fd(), self.vcpu_mmap_size) {
            Ok(run) => run,
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        };
        let notify = Arc::new(VcpuNotify {
            active_space: AtomicU64::new(0),
            running_tlb_gen: AtomicU64::new(0),
            run_tid: AtomicI32::new(0),
            kick_pending: AtomicBool::new(false),
            shootdown_pending: AtomicBool::new(false),
            destroyed: AtomicBool::new(false),
            run,
        });

        let dirty_ring = if self.dirty_mode == KvmDirtyMode::DirtyRing {
            match VcpuDirtyRing::map(vcpu_fd.as_raw_fd(), self.dirty_ring_size) {
                Ok(ring) => Some(ring),
                Err(err) => {
                    release_page();
                    return Err(errno_to_platform_error(err));
                }
            }
        } else {
            None
        };

        // Populate this vCPU's dedicated GDT + 64-bit TSS page in Slot 0.
        init_vcpu_sys_page(self.sys_ram_base, sys_page_idx);
        let page_va = KERNEL_VA_BASE + (sys_page_idx as u64) * PAGE_SIZE;

        // Configure CPUID first (KVM validates CR4 / XCR0 / MSRs against CPUID).
        let (cpuid_entries, enable_osxsave, guest_xcr0) = build_vcpu_cpuid(
            &self.supported_cpuid,
            &self.xsave,
            &cfg.cpu_features,
            kvm_vcpu_idx,
        );
        if let Err(e) = set_vcpu_cpuid(vcpu_fd.as_raw_fd(), &cpuid_entries) {
            release_page();
            return Err(e);
        }

        // Configure SYSCALL/SYSRET MSRs (`STAR`, `LSTAR`, `CSTAR`, `SFMASK`, `KERNEL_GS_BASE`).
        let msrs = KvmMsrs {
            nmsrs: 5,
            pad: 0,
            entries: [
                KvmMsrEntry {
                    index: MSR_STAR,
                    reserved: 0,
                    data: GUEST_MSR_STAR,
                },
                KvmMsrEntry {
                    index: MSR_LSTAR,
                    reserved: 0,
                    data: LSTAR_VA,
                },
                KvmMsrEntry {
                    index: MSR_CSTAR,
                    reserved: 0,
                    data: 0,
                },
                KvmMsrEntry {
                    index: MSR_SFMASK,
                    reserved: 0,
                    data: GUEST_MSR_SFMASK,
                },
                KvmMsrEntry {
                    index: MSR_KERNEL_GS_BASE,
                    reserved: 0,
                    data: vcpu_scratch_va(sys_page_idx),
                },
            ],
        };
        match kvm_ioctl(
            vcpu_fd.as_raw_fd(),
            KVM_SET_MSRS,
            (&raw const msrs) as c_long,
        ) {
            Ok(5) => {}
            Ok(_) => {
                release_page();
                return Err(PlatformError::Backend(EIO));
            }
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        }

        if self.has_tsc_offset_ctrl {
            let offset = 0u64;
            let attr = KvmDeviceAttr {
                flags: 0,
                group: KVM_VCPU_TSC_CTRL,
                attr: KVM_VCPU_TSC_OFFSET,
                addr: (&raw const offset) as u64,
            };
            if let Err(err) = kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_SET_DEVICE_ATTR,
                (&raw const attr) as c_long,
            ) {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        }

        // Read initial `sregs` to preserve KVM's default `apic_base`.
        let mut base_sregs = KvmSregs::default();
        if let Err(err) = kvm_ioctl(
            vcpu_fd.as_raw_fd(),
            KVM_GET_SREGS,
            (&raw mut base_sregs) as c_long,
        ) {
            release_page();
            return Err(errno_to_platform_error(err));
        }

        let mut cr4 = GUEST_CR4_BASE;
        if enable_osxsave && self.has_xsave && self.has_xcrs {
            cr4 |= CR4_OSXSAVE;
        }

        base_sregs.cr0 = GUEST_CR0;
        base_sregs.cr2 = 0;
        base_sregs.cr3 = 0;
        base_sregs.cr4 = cr4;
        base_sregs.cr8 = 0;
        base_sregs.efer = GUEST_EFER;
        base_sregs.interrupt_bitmap = [0; 4];
        base_sregs.gdt = KvmDtable {
            base: page_va + VCPU_GDT_OFFSET as u64,
            limit: VCPU_GDT_LIMIT,
            padding: [0; 3],
        };
        base_sregs.idt = KvmDtable {
            base: IDT_VA,
            limit: (PAGE_SIZE - 1) as u16,
            padding: [0; 3],
        };
        base_sregs.cs = user_cs_segment();
        base_sregs.ss = user_ds_segment(USER_DS as u16, 0);
        base_sregs.ds = user_ds_segment(0, 0);
        base_sregs.es = user_ds_segment(0, 0);
        base_sregs.fs = user_ds_segment(0, 0);
        base_sregs.gs = user_ds_segment(0, 0);
        base_sregs.tr = tss_segment(page_va + VCPU_TSS_OFFSET as u64);
        base_sregs.ldt = unusable_ldt_segment();

        // Program XCR0 (`guest_xcr0`) if OSXSAVE is active; propagate errors.
        if enable_osxsave && self.has_xsave && self.has_xcrs {
            let mut xcrs = KvmXcrs {
                nr_xcrs: 1,
                flags: 0,
                ..KvmXcrs::default()
            };
            xcrs.xcrs[0] = KvmXcr {
                xcr: 0,
                reserved: 0,
                value: guest_xcr0,
            };
            if let Err(err) = kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_SET_XCRS,
                (&raw const xcrs) as c_long,
            ) {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        }

        // Initialize clean Linux x86-64 user FPU/SSE/XSAVE state (`fcw = 0x037f, mxcsr = 0x1f80`).
        let init_fp = self.xsave.init_image();
        if let Err(e) = write_fp_bytes_to_vcpu(
            vcpu_fd.as_raw_fd(),
            self.has_xsave,
            &self.xsave,
            guest_xcr0,
            &init_fp,
        ) {
            release_page();
            return Err(e);
        }

        let vcpu = Arc::new(Vcpu {
            fd: vcpu_fd,
            sys_page_idx,
            xcr0: guest_xcr0,
            notify,
            dirty_ring,
            exec: Mutex::new(VcpuExecState {
                at_sysret_stub: false,
                at_ring0_exc: false,
                sregs_ring3_synced: false,
                kernel_gs_base_unsettled: false,
                cached_space: None,
                loaded_space: None,
                loaded_tlb_gen: 0,
                loaded_fs_base: 0,
                loaded_gs_base: 0,
                loaded_ds_sel: 0,
                loaded_es_sel: 0,
                loaded_fs_sel: 0,
                loaded_gs_sel: 0,
                base_sregs,
            }),
        });

        let mut vt = self
            .vcpu_table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = if !vt.vcpus.contains_key(&cfg.id) {
            cfg.id
        } else {
            loop {
                let candidate = VcpuId(vt.next_vcpu_id);
                vt.next_vcpu_id = vt.next_vcpu_id.wrapping_add(1);
                if !vt.vcpus.contains_key(&candidate) {
                    break candidate;
                }
            }
        };
        vt.vcpus.insert(id, vcpu);
        Ok(id)
    }

    fn destroy_vcpu(&self, vcpu_id: VcpuId) -> Result<(), PlatformError> {
        // Keep the vCPU visible in `vcpu_table` while draining any active `run()`
        // so concurrent `shootdown_space()` calls never miss it and `sys_page_idx`
        // is never recycled while its live GDT/TSS/stack page is in use.
        let vcpu = {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.vcpus
                .get(&vcpu_id)
                .cloned()
                .ok_or(PlatformError::InvalidArgument)?
        };
        if vcpu.notify.destroyed.swap(true, Ordering::SeqCst) {
            return Err(PlatformError::InvalidArgument);
        }

        let mut spins = 0u32;
        let exec_guard = loop {
            vcpu.notify.kick_pending.store(true, Ordering::SeqCst);
            vcpu.notify
                .immediate_exit_atomic()
                .store(1, Ordering::SeqCst);
            let tid = vcpu.notify.run_tid.load(Ordering::SeqCst);
            if tid > 0 {
                send_kick_signal(self.pid, tid);
            }
            match vcpu.exec.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    spins = spins.saturating_add(1);
                    if spins < 16 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(50));
                    }
                }
            }
        };
        // Drain this vCPU's dirty ring into the VM-wide pending buffer BEFORE
        // closing `vcpu_fd` so dirty pages from an exited thread are never lost.
        if self.dirty_mode == KvmDirtyMode::DirtyRing {
            let _ = self.drain_vcpu_dirty_ring(&vcpu, false);
        }

        // Release `exec` before acquiring `vcpu_table.write()` (zero lock nesting).
        // Any late caller that already cloned `Arc<Vcpu>` observes `destroyed == true`
        // immediately after locking `exec` without touching `sys_page_idx` or `KVM_RUN`.
        drop(exec_guard);

        let removed = {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = vt.vcpus.remove(&vcpu_id);
            vt.free_sys_pages.push(vcpu.sys_page_idx);
            removed
        };
        drop(removed);
        drop(vcpu);
        Ok(())
    }

    fn reset_vcpu(&self, vcpu_id: VcpuId) -> Result<(), PlatformError> {
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let mut exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }

        // `rest[1]` high 32 bits are `struct kvm_vcpu_events::flags`.
        let mut ev = KvmVcpuEvents::default();
        ev.rest[1] = u64::from(KVM_VCPUEVENT_VALID_SHADOW | KVM_VCPUEVENT_VALID_NMI_PENDING) << 32;
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_VCPU_EVENTS,
            (&raw const ev) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        let dbg = KvmDebugregs {
            db: [0; 4],
            dr6: DR6_FIXED_1,
            dr7: DR7_FIXED_1,
            flags: 0,
            reserved: [0; 9],
        };
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_DEBUGREGS,
            (&raw const dbg) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        if exec.kernel_gs_base_unsettled {
            vcpu.ioctl_set_msr(MSR_KERNEL_GS_BASE, vcpu_scratch_va(vcpu.sys_page_idx))?;
            exec.kernel_gs_base_unsettled = false;
        }

        // Zero the scratch area and Ring-0 exception stack; GDT (0x000) and TSS (0x100) are invariant.
        let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
        // SAFETY: `vcpu.sys_page_idx < SYS_RAM_PAGES` and `VCPU_SCRATCH_OFFSET < PAGE_SIZE_USIZE`,
        // and holding `vcpu.exec` guarantees no guest execution accesses this Slot-0 page.
        unsafe {
            core::ptr::write_bytes(
                (page_host + VCPU_SCRATCH_OFFSET) as *mut u8,
                0,
                PAGE_SIZE_USIZE - VCPU_SCRATCH_OFFSET,
            );
        }

        exec.at_sysret_stub = false;
        exec.at_ring0_exc = false;
        exec.sregs_ring3_synced = false;
        exec.cached_space = None;
        exec.loaded_space = None;
        exec.loaded_tlb_gen = 0;
        exec.loaded_fs_base = 0;
        exec.loaded_gs_base = 0;
        exec.loaded_ds_sel = 0;
        exec.loaded_es_sel = 0;
        exec.loaded_fs_sel = 0;
        exec.loaded_gs_sel = 0;
        exec.base_sregs.cr3 = 0;
        exec.base_sregs.ds = user_ds_segment(0, 0);
        exec.base_sregs.es = user_ds_segment(0, 0);
        exec.base_sregs.fs = user_ds_segment(0, 0);
        exec.base_sregs.gs = user_ds_segment(0, 0);

        vcpu.notify.kick_pending.store(false, Ordering::SeqCst);
        vcpu.notify.shootdown_pending.store(false, Ordering::SeqCst);
        vcpu.notify.running_tlb_gen.store(0, Ordering::Release);
        vcpu.notify
            .immediate_exit_atomic()
            .store(0, Ordering::SeqCst);
        if self.has_sync_regs {
            vcpu.set_dirty_regs(0);
        }

        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let run = match src {
            MapSource::Extents(r) => r,
            MapSource::Device(_) => return Err(PlatformError::Unsupported),
        };
        if run.len != at.len || !run.offset.is_multiple_of(PAGE_SIZE) {
            return Err(PlatformError::InvalidArgument);
        }
        let run_end = run
            .offset
            .checked_add(run.len)
            .ok_or(PlatformError::InvalidArgument)?;

        let (entry, fd_guard) = self
            .registry
            .get_with_guard(run.region)
            .ok_or(PlatformError::InvalidArgument)?;
        if entry.fd < 0 || entry.len == 0 || !entry.fd_offset.is_multiple_of(PAGE_SIZE) {
            return Err(PlatformError::InvalidArgument);
        }

        let (writable, aligned_len) = match entry.kind {
            RegionKind::SharedMemfd => {
                if !entry.len.is_multiple_of(PAGE_SIZE_USIZE) {
                    return Err(PlatformError::InvalidArgument);
                }
                (true, entry.len)
            }
            RegionKind::PrivateFile => {
                let padded = entry
                    .len
                    .checked_next_multiple_of(PAGE_SIZE_USIZE)
                    .ok_or(PlatformError::InvalidArgument)?;
                (false, padded)
            }
            RegionKind::PrivateAnon => return Err(PlatformError::InvalidArgument),
        };

        if run_end > aligned_len as u64 {
            return Err(PlatformError::InvalidArgument);
        }
        entry
            .fd_offset
            .checked_add(aligned_len as u64)
            .and_then(|end| i64::try_from(end).ok())
            .ok_or(PlatformError::InvalidArgument)?;
        if prot.write() && !writable {
            return Err(PlatformError::InvalidArgument);
        }

        // Register the whole backing region once as a single `KvmPlatform`-owned memslot
        // and pin `total_pages` so it cannot be reclaimed while we populate PTEs.
        let total_pages = at.len / PAGE_SIZE;
        let (new_slot_id, slot_gpa_base, backing_writable) = {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let dirty_on = self.dirty_tracking.load(Ordering::Acquire);
            ms.ensure_backing_and_pin(
                self.vm.as_raw_fd(),
                &self.registry,
                run.region,
                entry,
                fd_guard,
                aligned_len,
                writable,
                dirty_on,
                total_pages,
            )?
        };

        let vm_raw = self.vm.as_raw_fd();
        let (map_res, installed_pages, shootdown_gen, mut release_counts, retired_pts) = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SpaceTable { spaces, arena, .. } = &mut *st;
            if let Some(aspace) = spaces.get(&space) {
                let pml4_host = aspace.pml4.host_base;
                let handle = Arc::clone(&aspace.handle);

                let mut alloc_slot = || {
                    self.memslots
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .alloc_slot_id()
                };

                let mut slot_acc = SlotCountAcc::new(&self.memslots);
                let mut retired_pts = Vec::new();
                let mut quiesce_guard: Option<SpaceQuiesceGuard> = None;
                let mut overwrote_present = false;
                let mut installed = 0u64;
                let mut off = 0u64;
                let mut res = Ok(());

                while off < at.len {
                    let va = at.start + off;
                    let pd_host =
                        match ensure_pd_for_va(arena, vm_raw, pml4_host, va, &mut alloc_slot) {
                            Ok(h) => h,
                            Err(e) => {
                                res = Err(e);
                                break;
                            }
                        };
                    let pd_idx = ((va >> 21) & 0x1ff) as usize;
                    let remaining = at.len - off;
                    let gpa = slot_gpa_base + run.offset + off;

                    // Fast path: install a 2 MiB leaf PDE (`PDE_PS`) directly when VA, GPA,
                    // and remaining length are 2 MiB aligned.
                    if va.is_multiple_of(HUGE_PAGE_SIZE)
                        && remaining >= HUGE_PAGE_SIZE
                        && gpa.is_multiple_of(HUGE_PAGE_SIZE)
                    {
                        let new_pde = build_huge_pde(gpa, prot, backing_writable);
                        let cur_pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                        if !is_huge_pde(cur_pde)
                            && (cur_pde & PTE_PRESENT) != 0
                            && (new_pde & PTE_PRESENT) != 0
                        {
                            // Live `4 KiB -> 2 MiB` (`PS: 0 -> 1`) promotion: quiesce active
                            // vCPUs first to avoid x86-64 TLB multihit.
                            quiesce_guard.get_or_insert_with(|| {
                                SpaceQuiesceGuard::acquire(self, space, &handle)
                            });
                        }
                        let prev = arena.pte_swap(pd_host, pd_idx, new_pde, Ordering::AcqRel);
                        if is_huge_pde(prev) {
                            if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                slot_acc
                                    .record_gpa_pages(prev & PDE_HUGE_ADDR_MASK, HUGE_PAGE_PAGES);
                            }
                            if (prev & PTE_PRESENT) != 0 {
                                overwrote_present = true;
                            }
                        } else if (prev & PTE_PRESENT) != 0 {
                            // Replacing an existing 4 KiB PT page: force TLB shootdown before
                            // returning `old_pt` to the arena free list so no vCPU keeps a
                            // stale paging-structure cache entry pointing at it.
                            overwrote_present = true;
                            let old_pt_gpa = prev & PTE_ADDR_MASK;
                            if let Some(old_pt_host) = arena.gpa_to_host(old_pt_gpa) {
                                retire_pt_entries(arena, old_pt_host, &mut slot_acc);
                                retired_pts.push(PtPage {
                                    gpa: old_pt_gpa,
                                    host_base: old_pt_host,
                                });
                            }
                        }
                        installed += HUGE_PAGE_PAGES;
                        off += HUGE_PAGE_SIZE;
                        continue;
                    }

                    // 4 KiB leaf path: ensure a PT page exists at `(pd_host, pd_idx)`,
                    // splitting an existing 2 MiB leaf PDE first when needed.
                    let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                    let mut pending_split_pt: Option<PtPage> = None;
                    let pt_host = if is_huge_pde(pde) {
                        if (pde & PTE_PRESENT) != 0 {
                            // Live `2 MiB -> 4 KiB` (`PS: 1 -> 0`) split: quiesce active vCPUs
                            // before replacing the huge PDE to avoid x86-64 TLB multihit.
                            quiesce_guard.get_or_insert_with(|| {
                                SpaceQuiesceGuard::acquire(self, space, &handle)
                            });
                            overwrote_present = true;
                        }
                        match prepare_split_huge_pde(arena, vm_raw, pde, &mut alloc_slot) {
                            Ok(pt) => {
                                pending_split_pt = Some(pt);
                                pt.host_base
                            }
                            Err(e) => {
                                res = Err(e);
                                break;
                            }
                        }
                    } else if (pde & PTE_PRESENT) != 0 {
                        match arena.gpa_to_host(pde & PTE_ADDR_MASK) {
                            Some(h) => h,
                            None => {
                                res = Err(PlatformError::Backend(EFAULT));
                                break;
                            }
                        }
                    } else {
                        match arena.alloc_page(vm_raw, alloc_slot) {
                            Ok(child) => {
                                let new_entry = child.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                                arena.pte_store(pd_host, pd_idx, new_entry, Ordering::Release);
                                child.host_base
                            }
                            Err(e) => {
                                res = Err(e);
                                break;
                            }
                        }
                    };

                    let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                    let remaining_pages = (remaining / PAGE_SIZE) as usize;
                    let batch = remaining_pages.min(512 - pt_start_idx);

                    for i in 0..batch {
                        let page_off = off + (i as u64) * PAGE_SIZE;
                        let page_gpa = slot_gpa_base + run.offset + page_off;
                        let new_pte = build_leaf_pte(page_gpa, prot, backing_writable);
                        let prev =
                            arena.pte_swap(pt_host, pt_start_idx + i, new_pte, Ordering::AcqRel);
                        if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            slot_acc.record_gpa(prev & PTE_ADDR_MASK);
                        }
                        if (prev & PTE_PRESENT) != 0 {
                            overwrote_present = true;
                        }
                    }
                    if let Some(pt) = pending_split_pt {
                        let pd_entry = pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                        arena.pte_store(pd_host, pd_idx, pd_entry, Ordering::Release);
                    }
                    installed += batch as u64;
                    off += (batch as u64) * PAGE_SIZE;
                }

                // Always bump `tlb_gen` when any present PTE/PDE was overwritten or any PT page
                // was replaced — even if a later iteration failed with `OutOfMemory` — so no
                // vCPU keeps stale TLBs or paging-structure caches. Drop any `SpaceQuiesceGuard`
                // strictly after all mutations finish so its `Drop` advances `tlb_gen` before
                // releasing parked vCPUs.
                let shootdown_gen = if overwrote_present {
                    Some(handle.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1)
                } else {
                    None
                };
                drop(quiesce_guard);

                (res, installed, shootdown_gen, slot_acc.counts, retired_pts)
            } else {
                // `uninstalled = total_pages.saturating_sub(0)` below releases the
                // `total_pages` pinned by `ensure_backing_and_pin`; return an empty
                // map here so `mapped_pages` is never decremented twice.
                (
                    Err(PlatformError::InvalidArgument),
                    0u64,
                    None,
                    HashMap::new(),
                    Vec::new(),
                )
            }
        };

        if let Some(new_gen) = shootdown_gen {
            self.shootdown_space(space, new_gen);
        }

        if !retired_pts.is_empty() {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for pt in retired_pts {
                st.arena.free_page(pt);
            }
        }

        let uninstalled = total_pages.saturating_sub(installed_pages);
        if uninstalled > 0 {
            *release_counts.entry(new_slot_id).or_insert(0) += uninstalled;
        }
        if !release_counts.is_empty() {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.release_page_counts(self.vm.as_raw_fd(), &self.registry, &release_counts);
        }

        map_res
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let vm_raw = self.vm.as_raw_fd();
        let (res, new_gen) = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SpaceTable { spaces, arena, .. } = &mut *st;
            let aspace = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
            let pml4_host = aspace.pml4.host_base;
            let handle = Arc::clone(&aspace.handle);

            // Pass 1: validate read-only backing invariants before modifying any entry.
            if prot.write() {
                let mut off = 0u64;
                while off < at.len {
                    let va = at.start + off;
                    let remaining = at.len - off;
                    let step_to_2m = remaining.min(HUGE_PAGE_SIZE - (va & (HUGE_PAGE_SIZE - 1)));
                    if let Some(pd_host) = find_pd_for_va(arena, pml4_host, va) {
                        let pd_idx = ((va >> 21) & 0x1ff) as usize;
                        let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                        if is_huge_pde(pde) {
                            if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0
                                && (pde & PTE_SW_BACKING_WRITABLE) == 0
                            {
                                return Err(PlatformError::InvalidArgument);
                            }
                        } else if (pde & PTE_PRESENT) != 0
                            && let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK)
                        {
                            let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                            let batch = (step_to_2m / PAGE_SIZE) as usize;
                            for i in 0..batch {
                                let cur =
                                    arena.pte_load(pt_host, pt_start_idx + i, Ordering::Acquire);
                                if (cur & (PTE_PRESENT | PTE_SW_MAPPED)) != 0
                                    && (cur & PTE_SW_BACKING_WRITABLE) == 0
                                {
                                    return Err(PlatformError::InvalidArgument);
                                }
                            }
                        }
                    }
                    off += step_to_2m;
                }
            }

            let mut alloc_slot = || {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .alloc_slot_id()
            };

            let mut quiesce_guard: Option<SpaceQuiesceGuard> = None;
            let mut needs_shootdown = false;
            let mut off = 0u64;
            let mut res = Ok(());
            while off < at.len {
                let va = at.start + off;
                let remaining = at.len - off;
                let step_to_2m = remaining.min(HUGE_PAGE_SIZE - (va & (HUGE_PAGE_SIZE - 1)));
                if let Some(pd_host) = find_pd_for_va(arena, pml4_host, va) {
                    let pd_idx = ((va >> 21) & 0x1ff) as usize;
                    let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                    if is_huge_pde(pde) {
                        if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            let gpa = pde & PDE_HUGE_ADDR_MASK;
                            let backing_writable = (pde & PTE_SW_BACKING_WRITABLE) != 0;
                            let updated_huge = build_huge_pde(gpa, prot, backing_writable);
                            if (pde & !PTE_HW_AD_MASK) == updated_huge {
                                // Already has the exact requested protection (full or sub-2 MiB):
                                // skip splitting, skip quiescing, and skip TLB shootdown.
                            } else if va.is_multiple_of(HUGE_PAGE_SIZE)
                                && remaining >= HUGE_PAGE_SIZE
                            {
                                // Full 2 MiB update: modify the single leaf PDE in place.
                                arena.pte_store(pd_host, pd_idx, updated_huge, Ordering::Release);
                                if (pde & PTE_PRESENT) != 0 {
                                    needs_shootdown = true;
                                }
                            } else {
                                // Partial sub-2 MiB protect: quiesce active vCPUs if splitting
                                // a present 2 MiB PDE, populate the finished 4 KiB PT, then publish.
                                if (pde & PTE_PRESENT) != 0 {
                                    quiesce_guard.get_or_insert_with(|| {
                                        SpaceQuiesceGuard::acquire(self, space, &handle)
                                    });
                                }
                                let pt = match prepare_split_huge_pde(
                                    arena,
                                    vm_raw,
                                    pde,
                                    &mut alloc_slot,
                                ) {
                                    Ok(pt) => pt,
                                    Err(e) => {
                                        res = Err(e);
                                        break;
                                    }
                                };
                                let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                                let batch = (step_to_2m / PAGE_SIZE) as usize;
                                for i in 0..batch {
                                    let cur = arena.pte_load(
                                        pt.host_base,
                                        pt_start_idx + i,
                                        Ordering::Relaxed,
                                    );
                                    if (cur & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                        let page_gpa = cur & PTE_ADDR_MASK;
                                        let page_writable = (cur & PTE_SW_BACKING_WRITABLE) != 0;
                                        let updated = build_leaf_pte(page_gpa, prot, page_writable);
                                        arena.pte_store(
                                            pt.host_base,
                                            pt_start_idx + i,
                                            updated,
                                            Ordering::Relaxed,
                                        );
                                    }
                                }
                                let pd_entry = pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                                arena.pte_store(pd_host, pd_idx, pd_entry, Ordering::Release);
                                if (pde & PTE_PRESENT) != 0 {
                                    needs_shootdown = true;
                                }
                            }
                        }
                    } else if (pde & PTE_PRESENT) != 0
                        && let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK)
                    {
                        let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                        let batch = (step_to_2m / PAGE_SIZE) as usize;
                        for i in 0..batch {
                            let cur = arena.pte_load(pt_host, pt_start_idx + i, Ordering::Acquire);
                            if (cur & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                let gpa = cur & PTE_ADDR_MASK;
                                let backing_writable = (cur & PTE_SW_BACKING_WRITABLE) != 0;
                                let updated = build_leaf_pte(gpa, prot, backing_writable);
                                if (cur & !PTE_HW_AD_MASK) != updated {
                                    arena.pte_store(
                                        pt_host,
                                        pt_start_idx + i,
                                        updated,
                                        Ordering::Release,
                                    );
                                    if (cur & PTE_PRESENT) != 0 {
                                        needs_shootdown = true;
                                    }
                                }
                            }
                        }
                    }
                }
                off += step_to_2m;
            }

            let new_gen = if needs_shootdown {
                Some(handle.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1)
            } else {
                None
            };
            drop(quiesce_guard);
            (res, new_gen)
        };

        if let Some(new_gen) = new_gen {
            self.shootdown_space(space, new_gen);
        }
        res
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let vm_raw = self.vm.as_raw_fd();
        let (res, new_gen, counts, retired_pts) = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SpaceTable { spaces, arena, .. } = &mut *st;
            let aspace = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
            let pml4_host = aspace.pml4.host_base;
            let handle = Arc::clone(&aspace.handle);

            let mut alloc_slot = || {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .alloc_slot_id()
            };

            let mut slot_acc = SlotCountAcc::new(&self.memslots);
            let mut retired_pts = Vec::new();
            let mut quiesce_guard: Option<SpaceQuiesceGuard> = None;
            let mut needs_shootdown = false;
            let mut off = 0u64;
            let mut res = Ok(());

            while off < at.len {
                let va = at.start + off;
                let remaining = at.len - off;
                let step_to_2m = remaining.min(HUGE_PAGE_SIZE - (va & (HUGE_PAGE_SIZE - 1)));
                if let Some(pd_host) = find_pd_for_va(arena, pml4_host, va) {
                    let pd_idx = ((va >> 21) & 0x1ff) as usize;
                    let pde = arena.pte_load(pd_host, pd_idx, Ordering::Acquire);
                    if is_huge_pde(pde) {
                        if (pde & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                            if va.is_multiple_of(HUGE_PAGE_SIZE) && remaining >= HUGE_PAGE_SIZE {
                                let prev = arena.pte_swap(pd_host, pd_idx, 0, Ordering::AcqRel);
                                if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                    slot_acc.record_gpa_pages(
                                        prev & PDE_HUGE_ADDR_MASK,
                                        HUGE_PAGE_PAGES,
                                    );
                                    if (prev & PTE_PRESENT) != 0 {
                                        needs_shootdown = true;
                                    }
                                }
                            } else {
                                if (pde & PTE_PRESENT) != 0 {
                                    quiesce_guard.get_or_insert_with(|| {
                                        SpaceQuiesceGuard::acquire(self, space, &handle)
                                    });
                                }
                                let pt = match prepare_split_huge_pde(
                                    arena,
                                    vm_raw,
                                    pde,
                                    &mut alloc_slot,
                                ) {
                                    Ok(pt) => pt,
                                    Err(e) => {
                                        res = Err(e);
                                        break;
                                    }
                                };
                                let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                                let batch = (step_to_2m / PAGE_SIZE) as usize;
                                for i in 0..batch {
                                    let prev = arena.pte_swap(
                                        pt.host_base,
                                        pt_start_idx + i,
                                        0,
                                        Ordering::Relaxed,
                                    );
                                    if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                        slot_acc.record_gpa(prev & PTE_ADDR_MASK);
                                    }
                                }
                                let pd_entry = pt.gpa | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
                                arena.pte_store(pd_host, pd_idx, pd_entry, Ordering::Release);
                                if (pde & PTE_PRESENT) != 0 {
                                    needs_shootdown = true;
                                }
                            }
                        }
                    } else if (pde & PTE_PRESENT) != 0 {
                        if va.is_multiple_of(HUGE_PAGE_SIZE) && remaining >= HUGE_PAGE_SIZE {
                            // Full 2 MiB unmap of a 4 KiB PT page: clear the PDE, account
                            // all mapped leaf PTEs, and retire the PT page after shootdown.
                            let prev = arena.pte_swap(pd_host, pd_idx, 0, Ordering::AcqRel);
                            let old_pt_gpa = prev & PTE_ADDR_MASK;
                            if let Some(old_pt_host) = arena.gpa_to_host(old_pt_gpa) {
                                retire_pt_entries(arena, old_pt_host, &mut slot_acc);
                                retired_pts.push(PtPage {
                                    gpa: old_pt_gpa,
                                    host_base: old_pt_host,
                                });
                            }
                        } else if let Some(pt_host) = arena.gpa_to_host(pde & PTE_ADDR_MASK) {
                            let pt_start_idx = ((va >> 12) & 0x1ff) as usize;
                            let batch = (step_to_2m / PAGE_SIZE) as usize;
                            for i in 0..batch {
                                let prev =
                                    arena.pte_swap(pt_host, pt_start_idx + i, 0, Ordering::AcqRel);
                                if (prev & (PTE_PRESENT | PTE_SW_MAPPED)) != 0 {
                                    slot_acc.record_gpa(prev & PTE_ADDR_MASK);
                                    if (prev & PTE_PRESENT) != 0 {
                                        needs_shootdown = true;
                                    }
                                }
                            }
                        }
                    }
                }
                off += step_to_2m;
            }

            // Always shoot down before freeing `retired_pts` so no CPU can hold a stale
            // PDE paging-structure cache entry pointing to a recycled PT page.
            let new_gen = if needs_shootdown || !retired_pts.is_empty() {
                Some(handle.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1)
            } else {
                None
            };
            drop(quiesce_guard);
            (res, new_gen, slot_acc.counts, retired_pts)
        };

        if let Some(new_gen) = new_gen {
            self.shootdown_space(space, new_gen);
        }

        if !retired_pts.is_empty() {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for pt in retired_pts {
                st.arena.free_page(pt);
            }
        }

        if !counts.is_empty() {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.release_page_counts(self.vm.as_raw_fd(), &self.registry, &counts);
        }
        res
    }

    fn run(&self, vcpu_id: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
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
                write_u64_le(page_host, PAGE_SIZE_USIZE - 8, USER_DS);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 16, regs.rsp);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 24, user_rflags);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 32, USER_CS);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 40, regs.rip);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 48, regs.rax);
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
                vcpu.write_sync_regs(&entry_kvm_regs);
                let mut dirty = KVM_SYNC_X86_REGS;
                if need_sregs_sync {
                    vcpu.write_sync_sregs(&entry_sregs);
                    dirty |= KVM_SYNC_X86_SREGS;
                }
                vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                vcpu.set_dirty_regs(dirty);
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
                        vcpu.set_dirty_regs(0);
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
                        if !resuming_dirty_ring && self.has_sync_regs && vcpu.dirty_regs() != 0 {
                            exec.kernel_gs_base_unsettled = false;
                            vcpu.set_dirty_regs(0);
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
                            vcpu.read_sync_regs()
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
                            vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                            vcpu.set_dirty_regs(0);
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

    fn get_fp_state(&self, vcpu_id: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < self.xsave.size {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let _exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        read_fp_bytes_from_vcpu(
            vcpu.fd.as_raw_fd(),
            self.has_xsave,
            &self.xsave,
            vcpu.xcr0,
            out,
        )
    }

    fn set_fp_state(&self, vcpu_id: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < self.xsave.size {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let _exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        write_fp_bytes_to_vcpu(
            vcpu.fd.as_raw_fd(),
            self.has_xsave,
            &self.xsave,
            vcpu.xcr0,
            data,
        )
    }

    fn kick(&self, vcpu_id: VcpuId) -> Result<(), PlatformError> {
        let notify = {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.vcpus
                .get(&vcpu_id)
                .map(|v| Arc::clone(&v.notify))
                .ok_or(PlatformError::InvalidArgument)?
        };
        if notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }

        notify.kick_pending.store(true, Ordering::SeqCst);
        notify.immediate_exit_atomic().store(1, Ordering::SeqCst);
        let tid = notify.run_tid.load(Ordering::SeqCst);
        if tid > 0 {
            send_kick_signal(self.pid, tid);
        }
        Ok(())
    }

    fn set_dirty_tracking(&self, enabled: bool) -> Result<(), PlatformError> {
        let mut ms = self
            .memslots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.dirty_tracking.load(Ordering::Relaxed) == enabled
            && ms
                .slots
                .iter()
                .all(|s| !s.writable || s.dirty_logged == enabled)
        {
            return Ok(());
        }

        let vm_raw = self.vm.as_raw_fd();
        let mut flipped_indices: Vec<usize> = Vec::new();
        for idx in 0..ms.slots.len() {
            if !ms.slots[idx].writable || ms.slots[idx].dirty_logged == enabled {
                continue;
            }
            let flags = if enabled { KVM_MEM_LOG_DIRTY_PAGES } else { 0 };
            let mem = KvmUserspaceMemoryRegion {
                slot: ms.slots[idx].slot_id,
                flags,
                guest_phys_addr: ms.slots[idx].gpa_base,
                memory_size: ms.slots[idx].len as u64,
                userspace_addr: ms.slots[idx].owned_hva as u64,
            };
            if let Err(err) = kvm_ioctl(
                vm_raw,
                KVM_SET_USER_MEMORY_REGION,
                (&raw const mem) as c_long,
            ) {
                // Best-effort rollback of any slots flipped during this call so
                // per-slot `dirty_logged` stays synchronized with `self.dirty_tracking`.
                let revert_flags = if enabled { 0 } else { KVM_MEM_LOG_DIRTY_PAGES };
                for prev_idx in flipped_indices {
                    let prev = &mut ms.slots[prev_idx];
                    let revert_mem = KvmUserspaceMemoryRegion {
                        slot: prev.slot_id,
                        flags: revert_flags,
                        guest_phys_addr: prev.gpa_base,
                        memory_size: prev.len as u64,
                        userspace_addr: prev.owned_hva as u64,
                    };
                    if kvm_ioctl(
                        vm_raw,
                        KVM_SET_USER_MEMORY_REGION,
                        (&raw const revert_mem) as c_long,
                    )
                    .is_ok()
                    {
                        prev.dirty_logged = !enabled;
                    }
                }
                return Err(errno_to_platform_error(err));
            }
            ms.slots[idx].dirty_logged = enabled;
            flipped_indices.push(idx);
        }

        if !enabled {
            self.dirty_epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.dirty_tracking.store(enabled, Ordering::Release);
        drop(ms);

        // When disabling dirty tracking in dirty-ring mode, drain and reset all
        // vCPU rings and clear the pending dirty buffer so stale entries never
        // leak into a subsequent `set_dirty_tracking(true)`.
        if !enabled && self.dirty_mode == KvmDirtyMode::DirtyRing {
            self.discard_all_dirty_rings();
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.flush_deferred_slot_ids();
        }
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }
        if self.dirty_mode == KvmDirtyMode::DirtyRing {
            return self.take_dirty_ring();
        }
        let ms = self
            .memslots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }

        let vm_raw = self.vm.as_raw_fd();
        let mut ranges = Vec::new();
        for slot in &ms.slots {
            if !slot.dirty_logged {
                continue;
            }
            // Skip slots that are completely unmapped AND already released by the host.
            if slot.mapped_pages == 0 && self.registry.get(slot.region).is_none() {
                continue;
            }
            let num_pages = slot.len / PAGE_SIZE_USIZE;
            if num_pages == 0 {
                continue;
            }
            let words = num_pages.div_ceil(64);
            let mut bitmap = vec![0u64; words];
            let log = KvmDirtyLog {
                slot: slot.slot_id,
                padding1: 0,
                dirty_bitmap: bitmap.as_mut_ptr().cast::<u8>(),
            };
            match kvm_ioctl(vm_raw, KVM_GET_DIRTY_LOG, (&raw const log) as c_long) {
                Ok(_) => {
                    append_coalesced_dirty_ranges(slot.region, num_pages, &bitmap, &mut ranges);
                }
                Err(_) => {
                    // Conservative fallback: never silently report a dirty-logged slot
                    // clean on ioctl failure, which would silently corrupt snapshots.
                    ranges.push(DirtyRange {
                        region: slot.region,
                        page_offset: 0,
                        page_count: num_pages as u64,
                    });
                }
            }
        }
        Some(DirtyFrames { ranges })
    }
}

/// RAII guard for deferred slot IDs snapshotted at the start of `take_dirty_ring()`.
///
/// While held, the slot IDs are neither in `deferred_free_slot_ids` nor in
/// `free_slot_ids`, so no allocation can reuse them during the ring harvest.
/// Calling [`recycle`](Self::recycle) moves them into `free_slot_ids` once all
/// live vCPU rings have been harvested and reset; dropping without calling
/// `recycle` (on early return, reset error, or panic) restores them to
/// `deferred_free_slot_ids` so slot IDs are never leaked.
struct DeferredSlotGuard<'a> {
    platform: &'a KvmPlatform,
    ids: Vec<u32>,
}

impl<'a> DeferredSlotGuard<'a> {
    fn take(platform: &'a KvmPlatform) -> Self {
        let ids = if platform.has_deferred_slot_ids.load(Ordering::Acquire) {
            let mut ms = platform
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.take_deferred_slot_ids()
        } else {
            Vec::new()
        };
        Self { platform, ids }
    }

    fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn recycle(mut self) {
        if !self.ids.is_empty() {
            let ids = core::mem::take(&mut self.ids);
            let mut ms = self
                .platform
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.recycle_slot_ids(ids);
        }
    }
}

impl Drop for DeferredSlotGuard<'_> {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            let ids = core::mem::take(&mut self.ids);
            let mut ms = self
                .platform
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.restore_deferred_slot_ids(ids);
        }
    }
}

impl KvmPlatform {
    fn all_dirty_logged_ranges(&self, ms: &MemSlots) -> Vec<DirtyRange> {
        let mut ranges = Vec::new();
        for slot in &ms.slots {
            if !slot.dirty_logged {
                continue;
            }
            if slot.mapped_pages == 0 && self.registry.get(slot.region).is_none() {
                continue;
            }
            let num_pages = slot.len / PAGE_SIZE_USIZE;
            if num_pages == 0 {
                continue;
            }
            ranges.push(DirtyRange {
                region: slot.region,
                page_offset: 0,
                page_count: num_pages as u64,
            });
        }
        ranges
    }

    fn take_dirty_ring(&self) -> Option<DirtyFrames> {
        // After a failed reset the rings may hold harvested entries whose pages are
        // still writable: harvest and reset again before reporting everything dirty.
        let unknown = self.dirty_ring_unknown.swap(false, Ordering::AcqRel);

        // Snapshot already-deferred slot IDs BEFORE harvesting vCPU rings (no
        // other locks held, respecting `vcpu_table -> memslots -> dirty_ring`).
        let deferred_guard = DeferredSlotGuard::take(self);

        // Fast path for clean passes: check if any vCPU ring has a dirty entry
        // without acquiring `memslots` or issuing any KVM ioctl.
        let mut need_harvest = unknown || !deferred_guard.is_empty();
        if !need_harvest {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for vcpu in vt.vcpus.values() {
                if let Some(ref ring) = vcpu.dirty_ring
                    && ring.has_dirty()
                {
                    need_harvest = true;
                    break;
                }
            }
        }

        let mut dirty_pages = Vec::new();
        let mut total_harvested = 0usize;
        let mut all_dirty = None;

        if need_harvest {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ms = self
                .memslots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.dirty_tracking.load(Ordering::Acquire) {
                if unknown {
                    self.dirty_ring_unknown.store(true, Ordering::Release);
                }
                return None;
            }
            for vcpu in vt.vcpus.values() {
                if let Some(ref ring) = vcpu.dirty_ring {
                    total_harvested += ring.harvest(|slot_id, offset| {
                        if let Some(region) = ms.region_for_dirty_slot(slot_id, &self.registry) {
                            dirty_pages.push((region, offset));
                        }
                    });
                }
            }
            if unknown {
                all_dirty = Some(self.all_dirty_logged_ranges(&ms));
            }
        } else if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }

        let reset_ok = if total_harvested > 0 || unknown {
            match reset_dirty_rings(self.vm.as_raw_fd()) {
                Ok(_) => true,
                Err(_) => {
                    self.dirty_ring_unknown.store(true, Ordering::Release);
                    false
                }
            }
        } else {
            true
        };

        // Recycle deferred slot IDs only AFTER all live vCPU rings have been
        // harvested and reset (with no other locks held). Any vCPU destroyed
        // since the snapshot already drained its ring before leaving `vcpu_table`,
        // and acquiring `memslots.write()` synchronizes past any concurrent
        // `drain_vcpu_dirty_ring()` holding `memslots.read()`.
        if reset_ok {
            deferred_guard.recycle();
        } else {
            drop(deferred_guard);
        }

        {
            let mut pending = self
                .pending_dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !pending.is_empty() {
                dirty_pages.append(&mut pending);
            }
        }

        let ranges = match all_dirty {
            Some(mut all) => {
                // A slot mapped after `all` was taken is only in the harvested entries.
                dirty_pages.retain(|(region, _)| !all.iter().any(|r| r.region == *region));
                all.extend(coalesce_dirty_pages(dirty_pages));
                all
            }
            None => coalesce_dirty_pages(dirty_pages),
        };
        Some(DirtyFrames { ranges })
    }
}

#[cfg(test)]
mod tests {
    use rvisor_kernel_core::{ExtentRun, Host, HostRegion};

    use crate::LinuxHost;

    use super::*;

    /// Keeps `SIGCHLD` blocked on this thread. The spawner threads of the ptrace and systrap
    /// backends hold every signal blocked, so the exit of one of their stub children can leave
    /// a `SIGCHLD` pending for the process, and that interrupts a `KVM_RUN` on a thread that has
    /// it open. A test whose run has to reach its exit undisturbed holds this.
    struct SigchldBlocked(u64);

    impl SigchldBlocked {
        fn new() -> Self {
            use rvisor_kernel_abi::signal::{SIG_BLOCK, SIGCHLD};
            let mut old = 0;
            crate::sys::rt_sigprocmask(SIG_BLOCK, Some(&(1 << (SIGCHLD - 1))), Some(&mut old))
                .expect("block SIGCHLD");
            Self(old)
        }
    }

    impl Drop for SigchldBlocked {
        fn drop(&mut self) {
            use rvisor_kernel_abi::signal::SIG_SETMASK;
            let _ = crate::sys::rt_sigprocmask(SIG_SETMASK, Some(&self.0), None);
        }
    }

    #[test]
    fn dirty_ring_unknown_reports_all_dirty_logged_slots_and_clears_on_disable() {
        let host = LinuxHost::new();
        let kvm = match KvmPlatform::with_registry_and_dirty_mode(
            host.registry(),
            KvmDirtyMode::DirtyRing,
        ) {
            Ok(p) => p,
            Err(PlatformError::Unsupported) => return,
            Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
        };

        let reg_a = host.alloc_backing(4 * PAGE_SIZE_USIZE).expect("alloc a");
        let reg_b = host.alloc_backing(2 * PAGE_SIZE_USIZE).expect("alloc b");
        let space = kvm.new_address_space().expect("new_address_space");
        kvm.map(
            space,
            GuestRange::new(0x0040_0000, 4 * PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: reg_a.id,
                offset: 0,
                len: 4 * PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map a");
        kvm.map(
            space,
            GuestRange::new(0x0080_0000, 2 * PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: reg_b.id,
                offset: 0,
                len: 2 * PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map b");

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");
        assert!(
            kvm.take_dirty()
                .expect("initial take_dirty")
                .ranges
                .is_empty()
        );

        kvm.dirty_ring_unknown.store(true, Ordering::Release);
        let mut ranges = kvm.take_dirty().expect("take_dirty after unknown").ranges;
        ranges.sort_by_key(|r| (r.region.0, r.page_offset));
        let mut expected = vec![
            DirtyRange {
                region: reg_a.id,
                page_offset: 0,
                page_count: 4,
            },
            DirtyRange {
                region: reg_b.id,
                page_offset: 0,
                page_count: 2,
            },
        ];
        expected.sort_by_key(|r| (r.region.0, r.page_offset));
        assert_eq!(ranges, expected);
        assert!(
            kvm.take_dirty()
                .expect("take_dirty after flag cleared")
                .ranges
                .is_empty()
        );

        // An entry for a region the every-page report does not cover is kept;
        // one for a covered region is not reported twice.
        let stray = RegionId(reg_b.id.0 + 1000);
        kvm.dirty_ring_unknown.store(true, Ordering::Release);
        kvm.pending_dirty
            .lock()
            .unwrap()
            .extend([(stray, 7), (reg_a.id, 1)]);
        let ranges = kvm
            .take_dirty()
            .expect("take_dirty with a stray pending entry")
            .ranges;
        assert_eq!(ranges.len(), 3);
        assert!(ranges.contains(&DirtyRange {
            region: stray,
            page_offset: 7,
            page_count: 1,
        }));
        assert_eq!(ranges.iter().filter(|r| r.region == reg_a.id).count(), 1);

        kvm.dirty_ring_unknown.store(true, Ordering::Release);
        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true) second window");
        assert!(
            kvm.take_dirty()
                .expect("take_dirty in new window")
                .ranges
                .is_empty()
        );

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false) final");
        kvm.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(reg_b.id).expect("release b");
        host.release_region(reg_a.id).expect("release a");
    }

    const KVM_EXIT_DEBUG: u32 = 4;
    const KVM_SET_GUEST_DEBUG: c_long = 0x4048_ae9b;
    const KVM_GUESTDBG_ENABLE: u32 = 0x0000_0001;
    const KVM_GUESTDBG_SINGLESTEP: u32 = 0x0000_0002;
    const KVM_GUESTDBG_USE_HW_BP: u32 = 0x0002_0000;

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmGuestDebug {
        control: u32,
        pad: u32,
        debugreg: [u64; 8],
    }

    const _: () = assert!(core::mem::size_of::<KvmGuestDebug>() == 72);

    const EXPECTED_LSTAR_OFFSETS: &[u64] = &[
        0x00, // swapgs
        0x03, // mov gs:[0x00], rax
        0x0c, // mov gs:[0x08], rcx
        0x15, // mov gs:[0x10], rdx
        0x1e, // mov gs:[0x28], ds
        0x26, // mov gs:[0x2a], es
        0x2e, // mov gs:[0x2c], fs
        0x36, // mov gs:[0x2e], gs
        0x3e, // mov ecx, MSR_FS_BASE
        0x43, // rdmsr
        0x45, // mov gs:[0x18], eax
        0x4d, // mov gs:[0x1c], edx
        0x55, // mov ecx, MSR_KERNEL_GS_BASE
        0x5a, // rdmsr
        0x5c, // mov gs:[0x20], eax
        0x64, // mov gs:[0x24], edx
        0x6c, // mov rax, gs:[0x00]
        0x75, // mov rcx, gs:[0x08]
        0x7e, // mov rdx, gs:[0x10]
        0x87, // swapgs
        0x8a, // out 0x80, al
    ];

    fn set_guest_debug(vcpu: &Vcpu, dbg: &KvmGuestDebug) {
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_GUEST_DEBUG,
            (&raw const *dbg) as c_long,
        )
        .expect("KVM_SET_GUEST_DEBUG");
    }

    fn run_vcpu_until_exit(vcpu: &Vcpu, has_sync_regs: bool, load_initial: bool) -> u32 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        for _ in 0..4096 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for KVM_RUN debug exit"
            );
            if has_sync_regs && !load_initial {
                vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                vcpu.set_dirty_regs(0);
            }
            // SAFETY: `vcpu.fd` is a live KVM vCPU fd and caller holds `vcpu.exec`.
            let rc = unsafe {
                syscall(
                    SYS_IOCTL,
                    vcpu.fd.as_raw_fd() as c_long,
                    KVM_RUN,
                    0 as c_long,
                )
            };
            if rc < 0 {
                let err = last_errno();
                if err == EINTR || err == EAGAIN {
                    continue;
                }
                panic!("KVM_RUN failed with errno {err}");
            }
            let reason = vcpu.exit_reason();
            if reason == KVM_EXIT_INTR {
                continue;
            }
            return reason;
        }
        panic!("exceeded KVM_RUN retry limit waiting for debug exit");
    }

    fn emit_mov_rip_rel_store(code: &mut Vec<u8>, code_va: u64, target_va: u64, reg: u8) {
        let rex = if reg >= 8 { 0x4cu8 } else { 0x48u8 };
        let modrm = ((reg & 7) << 3) | 5;
        let next_rip = code_va + (code.len() + 7) as u64;
        let disp = i32::try_from(target_va as i64 - next_rip as i64).expect("disp32 range");
        code.push(rex);
        code.push(0x89);
        code.push(modrm);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    struct LstarBoundaryGuest {
        backing: HostRegion,
        space: SpaceId,
        vcpu_id: VcpuId,
        tls_fs_va: u64,
        tls_gs_va: u64,
        fs_sentinel: u64,
        gs_sentinel: u64,
        expected_rax: u64,
        syscall_ret_val: u64,
        post_syscall_rip: u64,
        expected_eflags: u64,
        init_regs: Regs,
    }

    impl LstarBoundaryGuest {
        fn setup(kvm: &KvmPlatform, host: &LinuxHost) -> Self {
            let backing = host.alloc_backing(5 * PAGE_SIZE_USIZE).expect("alloc");
            let code_va = 0x0000_0001_0040_0000u64;
            let result_va = 0x0000_0001_0040_1000u64;
            let tls_fs_va = 0x0000_0002_0050_0000u64;
            let tls_gs_va = 0x0000_0003_0060_0000u64;
            let stack_va = 0x0000_0004_0070_0000u64;

            let fs_sentinel = 0xa1b2_c3d4_e5f6_0718u64;
            let gs_sentinel = 0x9988_7766_5544_3322u64;
            write_u64_le(backing.base, 2 * PAGE_SIZE_USIZE, fs_sentinel);
            write_u64_le(backing.base, 3 * PAGE_SIZE_USIZE, gs_sentinel);

            let expected_rax = 0x1111_2222_3333_0027u64;
            let syscall_ret_val = 0x55aa_66bb_77cc_88ddu64;

            // Guest code: load ds = USER_CS, es = USER32_CS, rax = expected_rax; syscall #1;
            // then snapshot all 16 GPRs + rflags + fs:[0] + gs:[0] + ds/es/fs/gs into result_va
            // and execute syscall #2 (rax = 60, rdi = 0x42).
            let mut code = Vec::new();
            code.extend_from_slice(&[0x66, 0xb8, USER_CS as u8, 0x00]); // mov ax, USER_CS
            code.extend_from_slice(&[0x8e, 0xd8]); // mov ds, ax
            code.extend_from_slice(&[0x66, 0xb8, USER32_CS as u8, 0x00]); // mov ax, USER32_CS
            code.extend_from_slice(&[0x8e, 0xc0]); // mov es, ax
            code.extend_from_slice(&[0x48, 0xb8]); // movabs rax, expected_rax
            code.extend_from_slice(&expected_rax.to_le_bytes());
            code.extend_from_slice(&[0x0f, 0x05]); // syscall #1
            let post_syscall_rip = code_va + code.len() as u64;

            // Slots 0..16: rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8..r15 (hardware encoding order).
            for reg in 0u8..16 {
                emit_mov_rip_rel_store(&mut code, code_va, result_va + u64::from(reg) * 8, reg);
            }
            // Slot 16: rflags via pushfq; pop rax.
            code.extend_from_slice(&[0x9c, 0x58]);
            emit_mov_rip_rel_store(&mut code, code_va, result_va + 16 * 8, 0);
            // Slot 17: fs:[0].
            code.extend_from_slice(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00]);
            emit_mov_rip_rel_store(&mut code, code_va, result_va + 17 * 8, 0);
            // Slot 18: gs:[0].
            code.extend_from_slice(&[0x65, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00]);
            emit_mov_rip_rel_store(&mut code, code_va, result_va + 18 * 8, 0);
            // Slots 19..23: ds, es, fs, gs.
            for (idx, modrm) in [(19u64, 0xd8u8), (20, 0xc0), (21, 0xe0), (22, 0xe8)] {
                code.extend_from_slice(&[0x31, 0xc0, 0x66, 0x8c, modrm]);
                emit_mov_rip_rel_store(&mut code, code_va, result_va + idx * 8, 0);
            }
            // Second syscall through the normal PORT_SYSCALL path.
            code.extend_from_slice(&[0xb8, 60, 0, 0, 0]); // mov eax, 60
            code.extend_from_slice(&[0xbf, 0x42, 0, 0, 0]); // mov edi, 0x42
            code.extend_from_slice(&[0x0f, 0x05]); // syscall #2

            assert!(code.len() <= PAGE_SIZE_USIZE);
            // SAFETY: `backing.base` owns `5 * PAGE_SIZE_USIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(code.as_ptr(), backing.base as *mut u8, code.len());
            }

            let space = kvm.new_address_space().expect("new_address_space");
            let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
            for (i, (va, prot)) in [
                (code_va, Prot::READ.union(Prot::EXEC)),
                (result_va, Prot::READ.union(Prot::WRITE)),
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

            let expected_eflags =
                eflags::DEFAULT_USER_EFLAGS | eflags::CF | eflags::ZF | eflags::OF;
            let init_regs = Regs {
                rax: 0x0101_0101_0101_0101,
                rbx: 0x0202_0202_0202_0202,
                rcx: 0x0303_0303_0303_0303,
                rdx: 0x0404_0404_0404_0404,
                rsi: 0x0505_0505_0505_0505,
                rdi: 0x0606_0606_0606_0606,
                rbp: 0x0707_0707_0707_0707,
                rsp: stack_va + PAGE_SIZE - 16,
                r8: 0x0808_0808_0808_0808,
                r9: 0x0909_0909_0909_0909,
                r10: 0x0a0a_0a0a_0a0a_0a0a,
                r11: 0x0b0b_0b0b_0b0b_0b0b,
                r12: 0x0c0c_0c0c_0c0c_0c0c,
                r13: 0x0d0d_0d0d_0d0d_0d0d,
                r14: 0x0e0e_0e0e_0e0e_0e0e,
                r15: 0x0f0f_0f0f_0f0f_0f0f,
                orig_rax: u64::MAX,
                rip: code_va,
                cs: USER_CS,
                eflags: expected_eflags,
                ss: USER_DS,
                fs_base: tls_fs_va,
                gs_base: tls_gs_va,
                ds: USER_DS,
                es: USER_DS,
                fs: 0,
                gs: 0,
            };

            Self {
                backing,
                space,
                vcpu_id,
                tls_fs_va,
                tls_gs_va,
                fs_sentinel,
                gs_sentinel,
                expected_rax,
                syscall_ret_val,
                post_syscall_rip,
                expected_eflags,
                init_regs,
            }
        }

        fn clear_result_page(&self) {
            // SAFETY: `[backing.base + PAGE_SIZE_USIZE .. +2*PAGE_SIZE_USIZE)` is the result page.
            unsafe {
                core::ptr::write_bytes(
                    (self.backing.base + PAGE_SIZE_USIZE) as *mut u8,
                    0,
                    PAGE_SIZE_USIZE,
                );
            }
        }

        fn assert_syscall1_regs(&self, regs: &Regs, ctx: &str) {
            assert_eq!(regs.rax, self.expected_rax, "{ctx}: rax");
            assert_eq!(regs.orig_rax, self.expected_rax, "{ctx}: orig_rax");
            assert_eq!(regs.rbx, self.init_regs.rbx, "{ctx}: rbx");
            assert_eq!(regs.rcx, self.post_syscall_rip, "{ctx}: rcx");
            assert_eq!(regs.rdx, self.init_regs.rdx, "{ctx}: rdx");
            assert_eq!(regs.rsi, self.init_regs.rsi, "{ctx}: rsi");
            assert_eq!(regs.rdi, self.init_regs.rdi, "{ctx}: rdi");
            assert_eq!(regs.rbp, self.init_regs.rbp, "{ctx}: rbp");
            assert_eq!(regs.rsp, self.init_regs.rsp, "{ctx}: rsp");
            assert_eq!(regs.r8, self.init_regs.r8, "{ctx}: r8");
            assert_eq!(regs.r9, self.init_regs.r9, "{ctx}: r9");
            assert_eq!(regs.r10, self.init_regs.r10, "{ctx}: r10");
            assert_eq!(regs.r11, self.expected_eflags, "{ctx}: r11");
            assert_eq!(regs.r12, self.init_regs.r12, "{ctx}: r12");
            assert_eq!(regs.r13, self.init_regs.r13, "{ctx}: r13");
            assert_eq!(regs.r14, self.init_regs.r14, "{ctx}: r14");
            assert_eq!(regs.r15, self.init_regs.r15, "{ctx}: r15");
            assert_eq!(regs.rip, self.post_syscall_rip, "{ctx}: rip");
            assert_eq!(regs.eflags, self.expected_eflags, "{ctx}: eflags");
            assert_eq!(regs.cs, USER_CS, "{ctx}: cs");
            assert_eq!(regs.ss, USER_DS, "{ctx}: ss");
            assert_eq!(regs.fs_base, self.tls_fs_va, "{ctx}: fs_base");
            assert_eq!(regs.gs_base, self.tls_gs_va, "{ctx}: gs_base");
            assert_eq!(regs.ds, USER_CS, "{ctx}: ds");
            assert_eq!(regs.es, USER32_CS, "{ctx}: es");
            assert_eq!(regs.fs, 0, "{ctx}: fs");
            assert_eq!(regs.gs, 0, "{ctx}: gs");
        }

        fn assert_gs_page_untouched(&self, ctx: &str) {
            assert_eq!(
                read_u64_le(self.backing.base, 3 * PAGE_SIZE_USIZE),
                self.gs_sentinel,
                "{ctx}: guest GS page offset 0 sentinel corrupted"
            );
            // SAFETY: `backing.base` owns 5 pages, so page 3 is valid and no vCPU is running.
            let rest = unsafe {
                core::slice::from_raw_parts(
                    (self.backing.base + 3 * PAGE_SIZE_USIZE + 8) as *const u8,
                    PAGE_SIZE_USIZE - 8,
                )
            };
            assert!(
                rest.iter().all(|&b| b == 0),
                "{ctx}: guest GS page modified past offset 0"
            );
        }

        fn assert_post_resume(&self, regs: &Regs, ctx: &str) {
            assert_eq!(regs.orig_rax, 60, "{ctx}: syscall #2 nr");
            assert_eq!(regs.rdi, 0x42, "{ctx}: syscall #2 arg");
            assert_eq!(regs.fs_base, self.tls_fs_va, "{ctx}: syscall #2 fs_base");
            assert_eq!(regs.gs_base, self.tls_gs_va, "{ctx}: syscall #2 gs_base");
            assert_eq!(regs.ds, USER_CS, "{ctx}: syscall #2 ds");
            assert_eq!(regs.es, USER32_CS, "{ctx}: syscall #2 es");
            assert_eq!(regs.fs, 0, "{ctx}: syscall #2 fs");
            assert_eq!(regs.gs, 0, "{ctx}: syscall #2 gs");

            let read_slot = |idx: usize| read_u64_le(self.backing.base, PAGE_SIZE_USIZE + idx * 8);
            let expected_slots: [(&str, u64); 23] = [
                ("guest rax", self.syscall_ret_val),
                ("guest rcx", self.post_syscall_rip),
                ("guest rdx", self.init_regs.rdx),
                ("guest rbx", self.init_regs.rbx),
                ("guest rsp", self.init_regs.rsp),
                ("guest rbp", self.init_regs.rbp),
                ("guest rsi", self.init_regs.rsi),
                ("guest rdi", self.init_regs.rdi),
                ("guest r8", self.init_regs.r8),
                ("guest r9", self.init_regs.r9),
                ("guest r10", self.init_regs.r10),
                ("guest r11", self.expected_eflags),
                ("guest r12", self.init_regs.r12),
                ("guest r13", self.init_regs.r13),
                ("guest r14", self.init_regs.r14),
                ("guest r15", self.init_regs.r15),
                ("guest rflags", self.expected_eflags),
                ("guest fs:[0]", self.fs_sentinel),
                ("guest gs:[0]", self.gs_sentinel),
                ("guest ds", USER_CS),
                ("guest es", USER32_CS),
                ("guest fs", 0),
                ("guest gs", 0),
            ];
            for (idx, (name, want)) in expected_slots.into_iter().enumerate() {
                assert_eq!(read_slot(idx), want, "{ctx}: post-resume {name}");
            }
        }

        fn teardown(self, kvm: &KvmPlatform, host: &LinuxHost) {
            kvm.destroy_vcpu(self.vcpu_id).expect("destroy_vcpu");
            kvm.destroy_address_space(self.space)
                .expect("destroy_space");
            host.release_region(self.backing.id)
                .expect("release backing");
        }
    }

    fn run_lstar_boundary_matrix(kvm: &KvmPlatform, host: &LinuxHost, label: &str) {
        let guest = LstarBoundaryGuest::setup(kvm, host);
        let vcpu = kvm.lookup_vcpu(guest.vcpu_id).expect("lookup_vcpu");
        let space_handle = kvm.lookup_space_handle(guest.space).expect("lookup_space");
        let mut covered = Vec::new();

        for step_idx in 0..=EXPECTED_LSTAR_OFFSETS.len() + 4 {
            guest.clear_result_page();

            let mut regs = guest.init_regs;
            let off = {
                let mut exec = vcpu.exec.lock().unwrap_or_else(|e| e.into_inner());
                let cur_gen = space_handle.tlb_gen.load(Ordering::Acquire);
                let user_rflags = sanitize_user_rflags(regs.eflags);
                let ds_seg = user_data_segment(regs.ds, 0);
                let es_seg = user_data_segment(regs.es, 0);
                let fs_seg = user_data_segment(regs.fs, regs.fs_base);
                let gs_seg = user_data_segment(regs.gs, regs.gs_base);
                exec.base_sregs.cr3 = space_handle.pml4_gpa;
                exec.base_sregs.ds = ds_seg;
                exec.base_sregs.es = es_seg;
                exec.base_sregs.fs = fs_seg;
                exec.base_sregs.gs = gs_seg;
                let entry_sregs = exec.base_sregs;
                let entry_kvm_regs = user_regs_to_kvm_regs(&regs, regs.rip, user_rflags);

                // Break cleanly at LSTAR_VA (offset 0x00) with a HW execution breakpoint so
                // `syscall` runs with TF=0 and saves the exact Ring-3 RFLAGS into R11.
                let mut hw_bp = KvmGuestDebug {
                    control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
                    pad: 0,
                    debugreg: [0; 8],
                };
                hw_bp.debugreg[0] = LSTAR_VA;
                hw_bp.debugreg[7] = 0x0000_0403;
                set_guest_debug(&vcpu, &hw_bp);

                if kvm.has_sync_regs {
                    vcpu.write_sync_regs(&entry_kvm_regs);
                    vcpu.write_sync_sregs(&entry_sregs);
                    vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                    vcpu.set_dirty_regs(KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS);
                } else {
                    vcpu.ioctl_set_sregs(&entry_sregs).expect("set_sregs");
                    vcpu.ioctl_set_regs(&entry_kvm_regs).expect("set_regs");
                }
                let reason = run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, true);
                assert_eq!(
                    reason, KVM_EXIT_DEBUG,
                    "{label} step {step_idx}: expected KVM_EXIT_DEBUG at LSTAR_VA"
                );
                exec.loaded_space = Some(guest.space);
                exec.loaded_tlb_gen = cur_gen;
                exec.loaded_fs_base = fs_seg.base;
                exec.loaded_gs_base = gs_seg.base;
                exec.loaded_ds_sel = ds_seg.selector;
                exec.loaded_es_sel = es_seg.selector;
                exec.loaded_fs_sel = fs_seg.selector;
                exec.loaded_gs_sel = gs_seg.selector;
                exec.at_sysret_stub = false;
                exec.at_ring0_exc = false;
                exec.sregs_ring3_synced = false;

                let rip0 = vcpu.ioctl_get_regs().expect("get_regs at LSTAR_VA").rip;
                assert_eq!(
                    rip0, LSTAR_VA,
                    "{label} step {step_idx}: HW BP missed LSTAR_VA"
                );

                if step_idx > 0 {
                    let ss = KvmGuestDebug {
                        control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP,
                        pad: 0,
                        debugreg: [0; 8],
                    };
                    set_guest_debug(&vcpu, &ss);
                    for s in 0..step_idx {
                        let r = run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, false);
                        assert_eq!(
                            r, KVM_EXIT_DEBUG,
                            "{label} step {step_idx} sub-step {s}: expected KVM_EXIT_DEBUG"
                        );
                    }
                }

                let cur_rip = vcpu.ioctl_get_regs().expect("get_regs at boundary").rip;
                assert!(
                    (LSTAR_VA..=LSTAR_VA + LSTAR_OUT_OFF).contains(&cur_rip),
                    "{label} step {step_idx}: rip {cur_rip:#x} outside LSTAR stub"
                );
                let off = cur_rip - LSTAR_VA;

                // Disable guest debug and run the exact async-exit recovery path.
                set_guest_debug(&vcpu, &KvmGuestDebug::default());
                let exit = kvm
                    .handle_async_exit(&vcpu, &mut exec, &mut regs)
                    .expect("handle_async_exit");
                assert_eq!(
                    exit,
                    Some(Exit::Syscall),
                    "{label} off {off:#x}: expected Exit::Syscall"
                );
                off
            };

            covered.push(off);
            let ctx = format!("{label} off {off:#x}");
            guest.assert_syscall1_regs(&regs, &ctx);

            // Resume via public `Platform::run` as the kernel would after handling the syscall.
            regs.rax = guest.syscall_ret_val;
            assert_eq!(
                kvm.run(guest.vcpu_id, guest.space, &mut regs)
                    .expect("resume run"),
                Exit::Syscall,
                "{ctx}: post-resume syscall #2"
            );
            guest.assert_post_resume(&regs, &ctx);

            if off == LSTAR_OUT_OFF {
                break;
            }
        }

        // Verify that one single-step past `LSTAR_OUT_OFF` executes `out 0x80, al` (KVM_EXIT_IO).
        {
            let mut exec = vcpu.exec.lock().unwrap_or_else(|e| e.into_inner());
            let mut hw_bp = KvmGuestDebug {
                control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
                pad: 0,
                debugreg: [0; 8],
            };
            hw_bp.debugreg[0] = LSTAR_VA + LSTAR_OUT_OFF;
            hw_bp.debugreg[7] = 0x0000_0403;
            set_guest_debug(&vcpu, &hw_bp);
            let entry_kvm_regs = user_regs_to_kvm_regs(
                &guest.init_regs,
                guest.init_regs.rip,
                sanitize_user_rflags(guest.init_regs.eflags),
            );
            if kvm.has_sync_regs {
                vcpu.write_sync_regs(&entry_kvm_regs);
                vcpu.write_sync_sregs(&exec.base_sregs);
                vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                vcpu.set_dirty_regs(KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS);
            } else {
                vcpu.ioctl_set_sregs(&exec.base_sregs).expect("set_sregs");
                vcpu.ioctl_set_regs(&entry_kvm_regs).expect("set_regs");
            }
            assert_eq!(
                run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, true),
                KVM_EXIT_DEBUG
            );
            assert_eq!(
                vcpu.ioctl_get_regs().expect("get_regs at out").rip,
                LSTAR_VA + LSTAR_OUT_OFF
            );
            set_guest_debug(
                &vcpu,
                &KvmGuestDebug {
                    control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP,
                    pad: 0,
                    debugreg: [0; 8],
                },
            );
            assert_eq!(
                run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, false),
                KVM_EXIT_IO
            );
            assert_eq!(vcpu.io_port(), PORT_SYSCALL);
            set_guest_debug(&vcpu, &KvmGuestDebug::default());
            exec.at_sysret_stub = false;
            exec.at_ring0_exc = false;
            exec.sregs_ring3_synced = false;
        }

        assert_eq!(
            covered.as_slice(),
            EXPECTED_LSTAR_OFFSETS,
            "{label}: covered LSTAR offsets did not match all instruction boundaries"
        );

        guest.teardown(kvm, host);
    }

    fn run_lstar_error_exit_repair(kvm: &KvmPlatform, host: &LinuxHost, label: &str) {
        let guest = LstarBoundaryGuest::setup(kvm, host);
        let vcpu = kvm.lookup_vcpu(guest.vcpu_id).expect("lookup_vcpu");

        for bp_off in [LSTAR_CLOBBER_START, LSTAR_SWAPGS_EXIT_OFF] {
            let ctx = format!("{label} bp {bp_off:#x}");
            guest.clear_result_page();

            let mut hw_bp = KvmGuestDebug {
                control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
                pad: 0,
                debugreg: [0; 8],
            };
            hw_bp.debugreg[0] = LSTAR_VA + bp_off;
            hw_bp.debugreg[7] = 0x0000_0403;
            set_guest_debug(&vcpu, &hw_bp);

            let mut regs = guest.init_regs;
            let err = kvm.run(guest.vcpu_id, guest.space, &mut regs);
            assert!(
                err.is_err(),
                "{ctx}: expected Platform::run error on KVM_EXIT_DEBUG"
            );
            assert_eq!(
                vcpu.ioctl_get_regs().expect("get_regs at bp").rip,
                LSTAR_VA + bp_off,
                "{ctx}: HW BP did not stop at expected LSTAR offset"
            );

            set_guest_debug(&vcpu, &KvmGuestDebug::default());

            let mut regs = guest.init_regs;
            assert_eq!(
                kvm.run(guest.vcpu_id, guest.space, &mut regs)
                    .expect("recovery run"),
                Exit::Syscall,
                "{ctx}: recovery run syscall #1"
            );
            guest.assert_syscall1_regs(&regs, &ctx);
            guest.assert_gs_page_untouched(&ctx);

            regs.rax = guest.syscall_ret_val;
            assert_eq!(
                kvm.run(guest.vcpu_id, guest.space, &mut regs)
                    .expect("resume run"),
                Exit::Syscall,
                "{ctx}: post-resume syscall #2"
            );
            guest.assert_post_resume(&regs, &ctx);
        }

        guest.teardown(kvm, host);
    }

    #[test]
    fn lstar_stub_every_instruction_boundary_recovers_and_resumes() {
        let host = LinuxHost::new();
        let kvm = match KvmPlatform::with_registry(host.registry()) {
            Ok(p) => p,
            Err(PlatformError::Unsupported) => return,
            Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
        };
        run_lstar_boundary_matrix(&kvm, &host, "sync_regs");

        let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
            .expect("KvmPlatform::with_registry_without_sync_regs");
        assert!(!kvm_no_sync.has_sync_regs());
        run_lstar_boundary_matrix(&kvm_no_sync, &host, "no_sync_regs");
    }

    #[test]
    fn lstar_stub_error_exit_repairs_kernel_gs_base() {
        let _sigchld = SigchldBlocked::new();
        let host = LinuxHost::new();
        let kvm = match KvmPlatform::with_registry(host.registry()) {
            Ok(p) => p,
            Err(PlatformError::Unsupported) => return,
            Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
        };
        run_lstar_error_exit_repair(&kvm, &host, "sync_regs");

        let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
            .expect("KvmPlatform::with_registry_without_sync_regs");
        assert!(!kvm_no_sync.has_sync_regs());
        run_lstar_error_exit_repair(&kvm_no_sync, &host, "no_sync_regs");
    }

    struct JoinGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for JoinGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn lstar_stub_continuous_kick_stress_preserves_regs_and_bases() {
        let host = LinuxHost::new();
        let kvm = match KvmPlatform::with_registry(host.registry()) {
            Ok(p) => Arc::new(p),
            Err(PlatformError::Unsupported) => return,
            Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
        };

        let backing = host.alloc_backing(4 * PAGE_SIZE_USIZE).expect("alloc");
        let code_va = 0x0000_0001_0040_0000u64;
        let tls_fs_va = 0x0000_0002_0050_0000u64;
        let tls_gs_va = 0x0000_0003_0060_0000u64;
        let stack_va = 0x0000_0004_0070_0000u64;

        let fs_sentinel = 0xdead_beef_cafe_1234u64;
        let gs_sentinel = 0xfeed_face_babe_5678u64;
        write_u64_le(backing.base, PAGE_SIZE_USIZE, fs_sentinel);
        write_u64_le(backing.base, 2 * PAGE_SIZE_USIZE, gs_sentinel);

        // Tight Ring-3 syscall loop that also reads fs:[0] and gs:[0] on every iteration.
        #[rustfmt::skip]
        let code: [u8; 27] = [
            // +0x00: mov r14, fs:[0]
            0x64, 0x4c, 0x8b, 0x34, 0x25, 0x00, 0x00, 0x00, 0x00,
            // +0x09: mov r15, gs:[0]
            0x65, 0x4c, 0x8b, 0x3c, 0x25, 0x00, 0x00, 0x00, 0x00,
            // +0x12: mov eax, 39
            0xb8, 39, 0, 0, 0,
            // +0x17: syscall
            0x0f, 0x05,
            // +0x19: jmp -27 (+0x00)
            0xeb, 0xe5,
        ];
        // SAFETY: `code.len() <= PAGE_SIZE_USIZE` and `backing.base` owns 4 pages.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), backing.base as *mut u8, code.len());
        }
        let valid_rips = [
            code_va,
            code_va + 0x09,
            code_va + 0x12,
            code_va + 0x17,
            code_va + 0x19,
        ];
        let post_syscall_rip = code_va + 0x19;

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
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

        let expected_eflags = eflags::DEFAULT_USER_EFLAGS | eflags::CF | eflags::OF;
        let syscall_ret_val = 0x1357_9bdf_2468_ace0u64;
        let init_regs = Regs {
            rax: syscall_ret_val,
            rbx: 0x1010_2020_3030_4040,
            rcx: post_syscall_rip,
            rdx: 0x2020_3030_4040_5050,
            rsi: 0x3030_4040_5050_6060,
            rdi: 0x4040_5050_6060_7070,
            rbp: 0x5050_6060_7070_8080,
            rsp: stack_va + PAGE_SIZE - 16,
            r8: 0x6060_7070_8080_9090,
            r9: 0x7070_8080_9090_a0a0,
            r10: 0x8080_9090_a0a0_b0b0,
            r11: expected_eflags,
            r12: 0x9090_a0a0_b0b0_c0c0,
            r13: 0xa0a0_b0b0_c0c0_d0d0,
            r14: fs_sentinel,
            r15: gs_sentinel,
            orig_rax: u64::MAX,
            rip: code_va,
            cs: USER_CS,
            eflags: expected_eflags,
            ss: USER_DS,
            fs_base: tls_fs_va,
            gs_base: tls_gs_va,
            ds: USER_CS,
            es: USER32_CS,
            fs: 0,
            gs: 0,
        };
        let mut regs = init_regs;

        let stop = Arc::new(AtomicBool::new(false));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let kicker_stop = Arc::clone(&stop);
        let kicker_kvm = Arc::clone(&kvm);
        let kicker = JoinGuard {
            stop: Arc::clone(&stop),
            handle: Some(std::thread::spawn(move || {
                let mut iter = 0u64;
                while !kicker_stop.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                    // Pace kicks across ~20-120 us so the vCPU completes syscalls while kicks
                    // continuously arrive across Ring 3 and inside the LSTAR stub.
                    let wait_us = 20 + (iter.wrapping_mul(37) % 100);
                    let until =
                        std::time::Instant::now() + std::time::Duration::from_micros(wait_us);
                    while std::time::Instant::now() < until {
                        if kicker_stop.load(Ordering::Acquire) {
                            return;
                        }
                        core::hint::spin_loop();
                    }
                    let _ = kicker_kvm.kick(vcpu_id);
                    iter = iter.wrapping_add(1);
                }
            })),
        };

        let mut syscalls = 0u64;
        let mut kicks = 0u64;

        while std::time::Instant::now() < deadline {
            let exit = kvm.run(vcpu_id, space, &mut regs).expect("run");
            let async_rip = kvm.last_async_rip.load(Ordering::Relaxed);
            let off_info = if (LSTAR_VA..=LSTAR_VA + LSTAR_OUT_OFF).contains(&async_rip) {
                format!("lstar_off={:#x}", async_rip - LSTAR_VA)
            } else {
                format!("async_rip={async_rip:#x}")
            };

            assert_eq!(regs.rbx, init_regs.rbx, "rbx mismatch ({off_info})");
            assert_eq!(regs.rcx, post_syscall_rip, "rcx mismatch ({off_info})");
            assert_eq!(regs.rdx, init_regs.rdx, "rdx mismatch ({off_info})");
            assert_eq!(regs.rsi, init_regs.rsi, "rsi mismatch ({off_info})");
            assert_eq!(regs.rdi, init_regs.rdi, "rdi mismatch ({off_info})");
            assert_eq!(regs.rbp, init_regs.rbp, "rbp mismatch ({off_info})");
            assert_eq!(regs.rsp, init_regs.rsp, "rsp mismatch ({off_info})");
            assert_eq!(regs.r8, init_regs.r8, "r8 mismatch ({off_info})");
            assert_eq!(regs.r9, init_regs.r9, "r9 mismatch ({off_info})");
            assert_eq!(regs.r10, init_regs.r10, "r10 mismatch ({off_info})");
            assert_eq!(regs.r11, expected_eflags, "r11 mismatch ({off_info})");
            assert_eq!(regs.r12, init_regs.r12, "r12 mismatch ({off_info})");
            assert_eq!(regs.r13, init_regs.r13, "r13 mismatch ({off_info})");
            assert_eq!(regs.r14, fs_sentinel, "r14 (fs:[0]) mismatch ({off_info})");
            assert_eq!(regs.r15, gs_sentinel, "r15 (gs:[0]) mismatch ({off_info})");
            assert_eq!(regs.cs, USER_CS, "cs mismatch ({off_info})");
            assert_eq!(regs.ss, USER_DS, "ss mismatch ({off_info})");
            assert_eq!(regs.fs_base, tls_fs_va, "fs_base mismatch ({off_info})");
            assert_eq!(regs.gs_base, tls_gs_va, "gs_base mismatch ({off_info})");
            assert_eq!(regs.ds, USER_CS, "ds mismatch ({off_info})");
            assert_eq!(regs.es, USER32_CS, "es mismatch ({off_info})");
            assert_eq!(regs.fs, 0, "fs mismatch ({off_info})");
            assert_eq!(regs.gs, 0, "gs mismatch ({off_info})");

            match exit {
                Exit::Syscall => {
                    syscalls += 1;
                    assert_eq!(regs.eflags, expected_eflags, "eflags mismatch ({off_info})");
                    assert_eq!(regs.orig_rax, 39, "orig_rax mismatch ({off_info})");
                    assert_eq!(regs.rax, 39, "rax mismatch ({off_info})");
                    assert_eq!(regs.rip, post_syscall_rip, "rip mismatch ({off_info})");
                    regs.rax = syscall_ret_val;
                }
                Exit::Kicked => {
                    kicks += 1;
                    assert_eq!(
                        regs.eflags & !eflags::RF,
                        expected_eflags,
                        "kick eflags mismatch ({off_info})"
                    );
                    assert!(
                        valid_rips.contains(&regs.rip),
                        "unexpected kick rip={:#x} ({off_info})",
                        regs.rip
                    );
                    let want_rax = if regs.rip == code_va + 0x17 {
                        39
                    } else {
                        syscall_ret_val
                    };
                    assert_eq!(
                        regs.rax, want_rax,
                        "kick rax mismatch at rip={:#x} ({off_info})",
                        regs.rip
                    );
                }
                other => panic!("unexpected exit {other:?} ({off_info})"),
            }
        }

        drop(kicker);
        let lstar_async = kvm.lstar_async_exits.load(Ordering::Relaxed);
        println!(
            "lstar_kick_stress: syscalls={syscalls} kicks={kicks} lstar_async_exits={lstar_async}"
        );
        assert!(syscalls > 0, "expected syscalls during 2s kick stress");
        assert!(kicks > 0, "expected Exit::Kicked during 2s kick stress");

        kvm.destroy_vcpu(vcpu_id).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy_space");
        host.release_region(backing.id).expect("release backing");
    }

    #[test]
    fn reset_vcpu_clears_debugregs_events_caches_scratch_and_unsettled_msr() {
        use rvisor_kernel_arch::Arch;
        use uapi::KVM_GET_DEBUGREGS;

        let _sigchld = SigchldBlocked::new();

        let host = crate::host::LinuxHost::new();
        let kvm = match KvmPlatform::with_registry(host.registry()) {
            Ok(k) => k,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping KVM unit test: /dev/kvm unavailable");
                return;
            }
            Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
        };

        let space_a = kvm.new_address_space().expect("space_a");
        let space_b = kvm.new_address_space().expect("space_b");
        let backing = host.alloc_backing(PAGE_SIZE_USIZE).expect("alloc backing");
        // `nop; mov eax, 39; syscall`
        let code: [u8; 8] = [0x90, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `backing.base` is a fresh writable page of `PAGE_SIZE_USIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), backing.base as *mut u8, code.len());
        }
        let code_va = 0x0000_0000_0040_0000u64;
        for space in [space_a, space_b] {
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
        }

        let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        // Run with TF=1 so hardware sets DR6.BS, then run cleanly to syscall (setting at_sysret_stub).
        let mut regs =
            rvisor_kernel_arch::x86_64::X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
        regs.eflags |= eflags::TF;
        assert_eq!(
            kvm.run(vcpu_id, space_a, &mut regs).expect("single-step"),
            Exit::Signal(SignalInfo {
                signo: SIGTRAP,
                code: TRAP_TRACE,
                addr: code_va + 1,
            })
        );
        regs.eflags &= !eflags::TF;
        regs.ds = USER_CS;
        regs.es = USER32_CS;
        assert_eq!(
            kvm.run(vcpu_id, space_a, &mut regs).expect("syscall"),
            Exit::Syscall
        );

        let vcpu = kvm.lookup_vcpu(vcpu_id).expect("lookup_vcpu");
        let space_a_handle = kvm.lookup_space_handle(space_a).expect("space_a handle");
        let strong_before = Arc::strong_count(&space_a_handle);

        // Also dirty hardware breakpoint DR0/DR7 on `code_va + 1`, set MOV-SS interrupt shadow,
        // and simulate an unsettled `MSR_KERNEL_GS_BASE`.
        {
            let mut exec = vcpu
                .exec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(exec.at_sysret_stub);
            assert!(exec.cached_space.is_some());
            assert_eq!(exec.loaded_space, Some(space_a));

            let dbg_dirty = KvmDebugregs {
                db: [code_va + 1, 0x1000, 0x2000, 0x3000],
                dr6: DR6_FIXED_1 | (1 << 14) | 1,
                dr7: DR7_FIXED_1 | 1, // L0 enabled on DR0
                flags: 0,
                reserved: [0; 9],
            };
            kvm_ioctl(
                vcpu.fd.as_raw_fd(),
                KVM_SET_DEBUGREGS,
                (&raw const dbg_dirty) as c_long,
            )
            .expect("KVM_SET_DEBUGREGS dirty");

            let mut ev_dirty = KvmVcpuEvents::default();
            // `interrupt.shadow` is byte 11 (`rest[0]` bits 24..32), `flags` is `rest[1]` high 32.
            ev_dirty.rest[0] = 1u64 << 24; // KVM_X86_SHADOW_INT_MOV_SS
            ev_dirty.rest[1] = u64::from(KVM_VCPUEVENT_VALID_SHADOW) << 32;
            kvm_ioctl(
                vcpu.fd.as_raw_fd(),
                KVM_SET_VCPU_EVENTS,
                (&raw const ev_dirty) as c_long,
            )
            .expect("KVM_SET_VCPU_EVENTS dirty");

            vcpu.ioctl_set_msr(MSR_KERNEL_GS_BASE, 0x0000_0000_1234_0000)
                .expect("dirty MSR_KERNEL_GS_BASE");
            exec.kernel_gs_base_unsettled = true;
        }
        kvm.kick(vcpu_id).expect("pre-kick");

        kvm.reset_vcpu(vcpu_id).expect("reset_vcpu");

        assert!(
            Arc::strong_count(&space_a_handle) < strong_before,
            "reset_vcpu must drop cached SpaceHandle Arc"
        );
        {
            let exec = vcpu
                .exec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!exec.at_sysret_stub);
            assert!(!exec.at_ring0_exc);
            assert!(!exec.sregs_ring3_synced);
            assert!(!exec.kernel_gs_base_unsettled);
            assert!(exec.cached_space.is_none());
            assert!(exec.loaded_space.is_none());
            assert_eq!(exec.loaded_tlb_gen, 0);
            assert_eq!(exec.loaded_fs_base, 0);
            assert_eq!(exec.loaded_gs_base, 0);
            assert_eq!(exec.loaded_ds_sel, 0);
            assert_eq!(exec.loaded_es_sel, 0);
            assert_eq!(exec.loaded_fs_sel, 0);
            assert_eq!(exec.loaded_gs_sel, 0);
            assert_eq!(exec.base_sregs.cr3, 0);
            assert_eq!(exec.base_sregs.ds.selector, 0);
            assert_eq!(exec.base_sregs.es.selector, 0);
            assert_eq!(exec.base_sregs.fs.selector, 0);
            assert_eq!(exec.base_sregs.gs.selector, 0);

            let mut dbg_after = KvmDebugregs::default();
            kvm_ioctl(
                vcpu.fd.as_raw_fd(),
                KVM_GET_DEBUGREGS,
                (&raw mut dbg_after) as c_long,
            )
            .expect("KVM_GET_DEBUGREGS after reset");
            assert_eq!(dbg_after.db, [0; 4], "DR0..3 must be cleared");
            assert_eq!(
                dbg_after.dr6 & 0x400f,
                0,
                "DR6.BS and DR6.B0..B3 must be clear"
            );
            assert_eq!(dbg_after.dr7, DR7_FIXED_1, "DR7 must be reset default");

            let mut ev_after = KvmVcpuEvents::default();
            kvm_ioctl(
                vcpu.fd.as_raw_fd(),
                KVM_GET_VCPU_EVENTS,
                (&raw mut ev_after) as c_long,
            )
            .expect("KVM_GET_VCPU_EVENTS after reset");
            assert_eq!(ev_after.exception_injected, 0);
            assert_eq!(ev_after.exception_pending, 0);
            assert_eq!(
                (ev_after.rest[0] >> 24) & 0xff,
                0,
                "interrupt.shadow must be 0"
            );

            let msr_after = vcpu
                .ioctl_get_msr(MSR_KERNEL_GS_BASE)
                .expect("get MSR_KERNEL_GS_BASE");
            assert_eq!(msr_after, vcpu_scratch_va(vcpu.sys_page_idx));

            let page_host = kvm.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
            for off in (VCPU_SCRATCH_OFFSET..PAGE_SIZE_USIZE).step_by(8) {
                assert_eq!(
                    read_u64_le(page_host, off),
                    0,
                    "per-vCPU Slot-0 scratch/stack offset {off:#x} must be zeroed"
                );
            }
        }
        assert!(!vcpu.notify.kick_pending.load(Ordering::Acquire));

        // Running in space_b must NOT hit DR0 breakpoint at `code_va + 1` or Exit::Kicked.
        let mut regs_b =
            rvisor_kernel_arch::x86_64::X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
        assert_eq!(
            kvm.run(vcpu_id, space_b, &mut regs_b)
                .expect("run in space_b after reset"),
            Exit::Syscall
        );
        assert_eq!(regs_b.orig_rax, 39);

        drop(space_a_handle);
        drop(vcpu);
        kvm.destroy_vcpu(vcpu_id).expect("destroy_vcpu");
        kvm.destroy_address_space(space_b).expect("destroy_space_b");
        kvm.destroy_address_space(space_a).expect("destroy_space_a");
        host.release_region(backing.id).expect("release backing");
    }

    #[test]
    fn pf_exit_uses_ring0_iret_fast_path_for_demand_and_cow_faults() {
        use rvisor_kernel_arch::Arch;

        let _sigchld = SigchldBlocked::new();

        let host = crate::host::LinuxHost::new();
        let kvm = match KvmPlatform::with_registry(host.registry()) {
            Ok(k) => k,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping KVM unit test: /dev/kvm unavailable");
                return;
            }
            Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
        };
        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let code_backing = host
            .alloc_backing(PAGE_SIZE_USIZE)
            .expect("alloc code backing");
        let data_backing = host
            .alloc_backing(PAGE_SIZE_USIZE)
            .expect("alloc data backing");
        let code_va = 0x0000_0000_0040_0000u64;
        let data_va = 0x0000_0000_0060_0000u64;
        let sentinel = 0x1122_3344_5566_7788u64;

        // mov [rdi], rbx; mov eax, 60; syscall
        let code: [u8; 10] = [0x48, 0x89, 0x1f, 0xb8, 60, 0, 0, 0, 0x0f, 0x05];
        // SAFETY: `code_backing.base` is a fresh writable page of `PAGE_SIZE_USIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_backing.base as *mut u8, code.len());
        }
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

        let mut regs =
            rvisor_kernel_arch::x86_64::X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
        regs.rdi = data_va;
        regs.rbx = sentinel;

        // 1. Unmapped write faults -> sets `at_ring0_exc` when `has_sync_regs` is active.
        assert_eq!(
            kvm.run(vcpu_id, space, &mut regs)
                .expect("first demand fault"),
            Exit::Fault {
                addr: data_va,
                access: Access::WRITE,
            }
        );
        let vcpu = kvm.lookup_vcpu(vcpu_id).expect("lookup vcpu");
        {
            let exec = vcpu
                .exec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(exec.at_ring0_exc, kvm.has_sync_regs);
            assert!(!exec.at_sysret_stub);
        }

        // 2. Map data_va READ-only (does not bump tlb_gen) -> resumes via `pop rax; iretq`
        //    without `KVM_SYNC_X86_SREGS`, then faults again with WRITE.
        kvm.map(
            space,
            GuestRange::new(data_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: data_backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        )
        .expect("map data RO");
        assert_eq!(
            kvm.run(vcpu_id, space, &mut regs)
                .expect("second RO write fault"),
            Exit::Fault {
                addr: data_va,
                access: Access::WRITE,
            }
        );
        let gen_before_protect = {
            let exec = vcpu
                .exec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(exec.at_ring0_exc, kvm.has_sync_regs);
            exec.loaded_tlb_gen
        };

        // 3. Upgrade data_va to READ|WRITE (bumps tlb_gen) -> resumes via `TLB_FLUSH_STUB_VA`
        //    without `KVM_SYNC_X86_SREGS`, stores `sentinel`, and reaches `syscall`.
        kvm.protect(
            space,
            GuestRange::new(data_va, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("protect data RW");
        assert_eq!(
            kvm.run(vcpu_id, space, &mut regs)
                .expect("post-COW syscall"),
            Exit::Syscall
        );
        assert_eq!(regs.orig_rax, 60);
        {
            let exec = vcpu
                .exec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(exec.at_sysret_stub);
            assert!(!exec.at_ring0_exc);
            assert!(exec.loaded_tlb_gen > gen_before_protect);
        }

        // SAFETY: `data_backing.base` is a valid readable page of `PAGE_SIZE_USIZE` bytes.
        let got = unsafe { core::ptr::read_unaligned(data_backing.base as *const u64) };
        assert_eq!(got, sentinel);

        drop(vcpu);
        kvm.destroy_vcpu(vcpu_id).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy_space");
        host.release_region(data_backing.id)
            .expect("release data backing");
        host.release_region(code_backing.id)
            .expect("release code backing");
    }
}
