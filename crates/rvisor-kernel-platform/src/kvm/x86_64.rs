//! Linux x86-64 `KvmPlatform` backend (K1: warden on host).
//!
//! Architecture summary:
//! - Guest executes in 64-bit Long Mode Ring 3 (`USER_CS = 0x33`, `USER_DS = 0x2b`,
//!   `IOPL = 0`).
//! - Every guest `syscall` enters a tiny supervisor-only Ring-0 `MSR_LSTAR` stub
//!   (`out 0x80, al; sysretq`) that exits to the host via `KVM_EXIT_IO` without
//!   clobbering any register. On steady-state syscall return (when `space`, TLB
//!   generation, `fs_base`/`gs_base`, and canonical `rip`/`rflags` are unchanged),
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
//! - `%fs`/`%gs` fast-path trade-off: `FSGSBASE` is hidden in CPUID and disabled
//!   in `CR4`, and Ring 0 never executes `swapgs`. To preserve single-ioctl
//!   `KVM_SYNC_X86_REGS` syscall latency, `KVM_GET_SREGS` is skipped on the
//!   syscall fast path and refreshed on slow-path `#PF` exits; guest Ring-3
//!   `mov fs/gs, ax` selector reloads without an intervening `#PF` are therefore
//!   not observed in `Regs` until a slow-path `sregs` read occurs.
//! - Signal requirement: host threads executing [`Platform::run`] MUST leave
//!   `SIGUSR1` unblocked so cross-thread `kick` and TLB shootdowns interrupt
//!   `KVM_RUN` promptly (together with mandatory `KVM_CAP_IMMEDIATE_EXIT`).

use core::arch::naked_asm;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rvisor_kernel_abi::signal::{
    BUS_ADRALN, KernelSigAction, SA_RESTORER, SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGSEGV,
    SIGSET_SIZE, SIGTRAP, SIGUSR1, SigSet,
};
use rvisor_kernel_arch::x86_64::{
    CANONICAL_USER_MAX, CpuFeatures, FpState, PAGE_SIZE, USER_CS, USER_DS, USER32_CS,
    X86_64_LAYOUT, XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK,
    XFEATURE_MASK_YMM, XFEATURE_MASK_ZMM_HI256, XSTATE_MIN_SIZE, eflags,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, DirtyRange, Exit, GuestRange, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use crate::host::{BackingEntry, BackingRegistry, OwnedFd as HostOwnedFd, RegionKind};
use crate::xsave::HostXsave;

// ---------------------------------------------------------------------------
// Linux x86-64 syscall & errno constants
// ---------------------------------------------------------------------------

const SYS_RT_SIGACTION: c_long = 13;
const SYS_IOCTL: c_long = 16;
const SYS_GETPID: c_long = 39;
const SYS_GETTID: c_long = 186;
const SYS_TGKILL: c_long = 234;

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EINTR: i32 = 4;
const EIO: i32 = 5;
const ENXIO: i32 = 6;
const E2BIG: i32 = 7;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const EFAULT: i32 = 14;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSYS: i32 = 38;

const O_RDWR: c_int = 2;
const O_CLOEXEC: c_int = 0x80000;
const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const MAP_SHARED: c_int = 0x01;
const MAP_PRIVATE: c_int = 0x02;
const MAP_ANONYMOUS: c_int = 0x20;
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

// Signal `si_code` values (`uapi/asm-generic/siginfo.h`).
const ILL_ILLOPC: i32 = 1;
const FPE_INTDIV: i32 = 1;
const FPE_FLTINV: i32 = 7;
const TRAP_TRACE: i32 = 2;

// ---------------------------------------------------------------------------
// KVM UAPI constants (verified against `/usr/include/linux/kvm.h` & `asm/kvm.h`)
// ---------------------------------------------------------------------------

const KVM_API_VERSION: c_long = 12;

const KVM_GET_API_VERSION: c_long = 0xae00;
const KVM_CREATE_VM: c_long = 0xae01;
const KVM_CHECK_EXTENSION: c_long = 0xae03;
const KVM_GET_VCPU_MMAP_SIZE: c_long = 0xae04;
const KVM_GET_SUPPORTED_CPUID: c_long = 0xc008_ae05;

const KVM_CREATE_VCPU: c_long = 0xae41;
const KVM_GET_DIRTY_LOG: c_long = 0x4010_ae42;
const KVM_SET_USER_MEMORY_REGION: c_long = 0x4020_ae46;
const KVM_SET_TSS_ADDR: c_long = 0xae47;
const KVM_SET_IDENTITY_MAP_ADDR: c_long = 0x4008_ae48;

const KVM_RUN: c_long = 0xae80;
const KVM_GET_REGS: c_long = 0x8090_ae81;
const KVM_SET_REGS: c_long = 0x4090_ae82;
const KVM_GET_SREGS: c_long = 0x8138_ae83;
const KVM_SET_SREGS: c_long = 0x4138_ae84;
const KVM_SET_MSRS: c_long = 0x4008_ae89;
const KVM_GET_FPU: c_long = 0x81a0_ae8c;
const KVM_SET_FPU: c_long = 0x41a0_ae8d;
const KVM_SET_CPUID2: c_long = 0x4008_ae90;
const KVM_GET_XSAVE: c_long = 0x9000_aea4;
const KVM_SET_XSAVE: c_long = 0x5000_aea5;
const KVM_SET_XCRS: c_long = 0x4188_aea7;
const KVM_SET_DEVICE_ATTR: c_long = 0x4018_aee1;
const KVM_GET_VCPU_EVENTS: c_long = 0x8040_ae9f;
const KVM_SET_VCPU_EVENTS: c_long = 0x4040_aea0;
const KVM_ENABLE_CAP: c_long = 0x4068_aea3;
const KVM_RESET_DIRTY_RINGS: c_long = 0xaec7;

const KVM_CAP_EXT_CPUID: c_long = 7;
const KVM_CAP_NR_MEMSLOTS: c_long = 10;
const KVM_CAP_XSAVE: c_long = 55;
const KVM_CAP_XCRS: c_long = 56;
const KVM_CAP_SYNC_REGS: c_long = 74;
const KVM_CAP_READONLY_MEM: c_long = 81;
const KVM_CAP_IMMEDIATE_EXIT: c_long = 136;
const KVM_CAP_VCPU_ATTRIBUTES: c_long = 127;
const KVM_CAP_DIRTY_LOG_RING: c_long = 192;

const KVM_VCPU_TSC_CTRL: u32 = 0;
const KVM_VCPU_TSC_OFFSET: u64 = 0;

const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
const KVM_MEM_READONLY: u32 = 1 << 1;

const KVM_DIRTY_LOG_PAGE_OFFSET: usize = 64;
const KVM_DIRTY_GFN_F_DIRTY: u32 = 1 << 0;
const KVM_DIRTY_GFN_F_RESET: u32 = 1 << 1;
const KVM_DIRTY_GFN_F_MASK: u32 = 0x3;
/// Preferred per-vCPU dirty ring size: 64 KiB (4096 `KvmDirtyGfn` entries).
const DIRTY_RING_PREFERRED_BYTES: usize = 64 * 1024;

const KVM_EXIT_IO: u32 = 2;
const KVM_EXIT_HLT: u32 = 5;
const KVM_EXIT_MMIO: u32 = 6;
const KVM_EXIT_SHUTDOWN: u32 = 8;
const KVM_EXIT_FAIL_ENTRY: u32 = 9;
const KVM_EXIT_INTR: u32 = 10;
const KVM_EXIT_INTERNAL_ERROR: u32 = 17;
const KVM_EXIT_DIRTY_RING_FULL: u32 = 31;

const KVM_SYNC_X86_REGS: u64 = 1 << 0;
const KVM_SYNC_X86_SREGS: u64 = 1 << 1;

// Exact byte offsets inside `struct kvm_run` on Linux x86-64.
const KVM_RUN_OFF_IMMEDIATE_EXIT: usize = 1;
const KVM_RUN_OFF_EXIT_REASON: usize = 8;
const KVM_RUN_OFF_IO_PORT: usize = 34;
const KVM_RUN_OFF_VALID_REGS: usize = 288;
const KVM_RUN_OFF_DIRTY_REGS: usize = 296;
const KVM_RUN_OFF_SYNC_REGS: usize = 304;
const KVM_RUN_OFF_SYNC_SREGS: usize = 448;
const KVM_RUN_MIN_SYNC_MMAP_SIZE: usize = KVM_RUN_OFF_SYNC_SREGS + core::mem::size_of::<KvmSregs>();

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
/// Offset of `sysretq` immediately after `out 0x80, al` (`0xe6 0x80`).
const LSTAR_SYSRET_VA: u64 = LSTAR_VA + 2;
/// Ring-0 architectural TLB-flush + Ring-3 return stub (`mov rax, cr3; mov cr3, rax; pop rax; iretq`).
const TLB_FLUSH_STUB_OFFSET: usize = 0x10;
const TLB_FLUSH_STUB_VA: u64 = RING0_STUBS_VA + TLB_FLUSH_STUB_OFFSET as u64;
const TLB_FLUSH_STUB_LEN: u64 = 9;
const TLB_FLUSH_POP_RAX_OFF: u64 = 6;
const IDT_STUB_OFFSET: usize = 0x40;
const IDT_STUB_BASE_VA: u64 = RING0_STUBS_VA + IDT_STUB_OFFSET as u64;
const IDT_STUB_STRIDE: u64 = 4;
const NUM_EXC_VECTORS: usize = 32;

const PORT_SYSCALL: u16 = 0x80;
const PORT_EXC_BASE: u16 = 0x90;

/// Per-vCPU page offsets inside Slot 0.
const VCPU_GDT_OFFSET: usize = 0x000;
const VCPU_TSS_OFFSET: usize = 0x100;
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

// CPUID feature bits.
const CPUID_LEAF1_ECX_FMA: u32 = 1 << 12;
const CPUID_LEAF1_ECX_XSAVE: u32 = 1 << 26;
const CPUID_LEAF1_ECX_OSXSAVE: u32 = 1 << 27;
const CPUID_LEAF1_ECX_AVX: u32 = 1 << 28;
const CPUID_LEAF1_ECX_F16C: u32 = 1 << 29;
/// Leaf 1 ECX bits dependent on AVX (`XFEATURE_MASK_YMM`).
const CPUID_LEAF1_ECX_AVX_DEPS: u32 =
    CPUID_LEAF1_ECX_FMA | CPUID_LEAF1_ECX_AVX | CPUID_LEAF1_ECX_F16C;

const CPUID_LEAF7_EBX_FSGSBASE: u32 = 1 << 0;
const CPUID_LEAF7_EBX_AVX2: u32 = 1 << 5;
const CPUID_LEAF7_EBX_MPX: u32 = 1 << 14;
const CPUID_LEAF7_EBX_AVX512F: u32 = 1 << 16;
/// Leaf 7 subleaf 0 EBX bits always hidden from KVM guests (FSGSBASE, MPX).
const CPUID_LEAF7_EBX_ALWAYS_STRIP: u32 = CPUID_LEAF7_EBX_FSGSBASE | CPUID_LEAF7_EBX_MPX;
/// Leaf 7 subleaf 0 EBX bits requiring AVX (`XFEATURE_MASK_YMM`).
const CPUID_LEAF7_EBX_AVX_DEPS: u32 = CPUID_LEAF7_EBX_AVX2;
/// Leaf 7 subleaf 0 EBX bits requiring AVX-512 (`XFEATURE_MASK_AVX512`):
/// AVX512F/DQ/IFMA/PF/ER/CD/BW/VL.
const CPUID_LEAF7_EBX_AVX512_DEPS: u32 =
    (1 << 16) | (1 << 17) | (1 << 21) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 30) | (1 << 31);

/// Leaf 7 subleaf 0 ECX bits always hidden from KVM guests (PKU, OSPKE).
const CPUID_LEAF7_ECX_ALWAYS_STRIP: u32 = (1 << 3) | (1 << 4);
/// Leaf 7 subleaf 0 ECX bits requiring AVX (VAES, VPCLMULQDQ).
const CPUID_LEAF7_ECX_AVX_DEPS: u32 = (1 << 9) | (1 << 10);
/// Leaf 7 subleaf 0 ECX bits requiring AVX-512 (AVX512_VBMI/VBMI2/VNNI/BITALG/VPOPCNTDQ).
const CPUID_LEAF7_ECX_AVX512_DEPS: u32 = (1 << 1) | (1 << 6) | (1 << 11) | (1 << 12) | (1 << 14);

/// Leaf 7 subleaf 0 EDX bits always hidden from KVM guests (AMX_BF16/TILE/INT8).
const CPUID_LEAF7_EDX_ALWAYS_STRIP: u32 = (1 << 22) | (1 << 24) | (1 << 25);
/// Leaf 7 subleaf 0 EDX bits requiring AVX-512 (AVX512_4VNNIW/4FMAPS/VP2INTERSECT/FP16).
const CPUID_LEAF7_EDX_AVX512_DEPS: u32 = (1 << 2) | (1 << 3) | (1 << 8) | (1 << 23);

/// Leaf 7 subleaf 1 EAX bits always hidden from KVM guests (AMX_FP16).
const CPUID_LEAF7_1_EAX_ALWAYS_STRIP: u32 = 1 << 21;
/// Leaf 7 subleaf 1 EAX bits requiring AVX (AVX_VNNI, AVX_IFMA).
const CPUID_LEAF7_1_EAX_AVX_DEPS: u32 = (1 << 4) | (1 << 23);
/// Leaf 7 subleaf 1 EAX bits requiring AVX-512 (AVX512_BF16).
const CPUID_LEAF7_1_EAX_AVX512_DEPS: u32 = 1 << 5;

/// Leaf 7 subleaf 1 EDX bits always hidden from KVM guests (AMX_COMPLEX, AVX10, APX_F).
const CPUID_LEAF7_1_EDX_ALWAYS_STRIP: u32 = (1 << 8) | (1 << 19) | (1 << 21);
/// Leaf 7 subleaf 1 EDX bits requiring AVX (AVX_VNNI_INT8, AVX_NE_CONVERT, AVX_VNNI_INT16).
const CPUID_LEAF7_1_EDX_AVX_DEPS: u32 = (1 << 4) | (1 << 5) | (1 << 10);

/// Extended leaf `0x8000_0001` ECX bits requiring AVX (AMD XOP, FMA4).
const CPUID_EXT1_ECX_AVX_DEPS: u32 = (1 << 11) | (1 << 16);

/// Architectural AVX-512 XCR0 component triplet (`opmask | ZMM_Hi256 | Hi16_ZMM`).
const XFEATURE_MASK_AVX512: u64 =
    XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM;
/// XCR0 vector components exposed to KVM guests (x87, SSE, AVX, AVX-512).
const KVM_VECTOR_XCR0: u64 = XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512;
/// Maximum standard-format XSAVE image size carried by `KVM_GET_XSAVE`/`KVM_SET_XSAVE` (`struct kvm_xsave`).
const KVM_XSAVE_MAX_SIZE: usize = core::mem::size_of::<KvmXsave>();

/// Mandatory architectural leaf 1 EDX bits required for 64-bit Long Mode + SSE2.
const REQUIRED_LEAF1_EDX: u32 = (1 << 0)  // FPU
    | (1 << 4)  // TSC
    | (1 << 5)  // MSR
    | (1 << 6)  // PAE
    | (1 << 8)  // CX8
    | (1 << 15) // CMOV
    | (1 << 23) // MMX
    | (1 << 24) // FXSR
    | (1 << 25) // SSE
    | (1 << 26); // SSE2

/// Mandatory architectural extended leaf `0x8000_0001` EDX bits required for
/// 64-bit Long Mode + `SYSCALL` + `NX`.
const REQUIRED_EXT1_EDX: u32 = (1 << 11) // SYSCALL
    | (1 << 20) // NX
    | (1 << 29); // LM

// ---------------------------------------------------------------------------
// KVM UAPI structures
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmUserspaceMemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmDeviceAttr {
    flags: u32,
    group: u32,
    attr: u64,
    addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KvmDirtyLog {
    slot: u32,
    padding1: u32,
    dirty_bitmap: *mut u8,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KvmEnableCap {
    cap: u32,
    flags: u32,
    args: [u64; 4],
    pad: [u8; 64],
}

#[repr(C)]
struct KvmDirtyGfn {
    flags: u32,
    slot: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct KvmRegs {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rsp: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
    rflags: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct KvmSegment {
    base: u64,
    limit: u32,
    selector: u16,
    typ: u8,
    present: u8,
    dpl: u8,
    db: u8,
    s: u8,
    l: u8,
    g: u8,
    avl: u8,
    unusable: u8,
    padding: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct KvmDtable {
    base: u64,
    limit: u16,
    padding: [u16; 3],
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct KvmSregs {
    cs: KvmSegment,
    ds: KvmSegment,
    es: KvmSegment,
    fs: KvmSegment,
    gs: KvmSegment,
    ss: KvmSegment,
    tr: KvmSegment,
    ldt: KvmSegment,
    gdt: KvmDtable,
    idt: KvmDtable,
    cr0: u64,
    cr2: u64,
    cr3: u64,
    cr4: u64,
    cr8: u64,
    efer: u64,
    apic_base: u64,
    interrupt_bitmap: [u64; 4],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KvmFpu {
    fpr: [[u8; 16]; 8],
    fcw: u16,
    fsw: u16,
    ftwx: u8,
    pad1: u8,
    last_opcode: u16,
    last_ip: u64,
    last_dp: u64,
    xmm: [[u8; 16]; 16],
    mxcsr: u32,
    pad2: u32,
}

impl Default for KvmFpu {
    fn default() -> Self {
        Self {
            fpr: [[0; 16]; 8],
            fcw: FpState::DEFAULT_FCW,
            fsw: 0,
            ftwx: 0,
            pad1: 0,
            last_opcode: 0,
            last_ip: 0,
            last_dp: 0,
            xmm: [[0; 16]; 16],
            mxcsr: FpState::DEFAULT_MXCSR,
            pad2: 0,
        }
    }
}

#[repr(C, align(64))]
#[derive(Copy, Clone)]
struct KvmXsave {
    region: [u32; 1024],
}

impl Default for KvmXsave {
    fn default() -> Self {
        Self { region: [0; 1024] }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmXcr {
    xcr: u32,
    reserved: u32,
    value: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmXcrs {
    nr_xcrs: u32,
    flags: u32,
    xcrs: [KvmXcr; 16],
    padding: [u64; 16],
}

/// `struct kvm_vcpu_events`; only the exception fields are interpreted.
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmVcpuEvents {
    exception_injected: u8,
    exception_nr: u8,
    exception_has_error_code: u8,
    exception_pending: u8,
    exception_error_code: u32,
    rest: [u64; 7],
}

const _: () = assert!(core::mem::size_of::<KvmVcpuEvents>() == 64);

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmMsrEntry {
    index: u32,
    reserved: u32,
    data: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KvmMsrs<const N: usize> {
    nmsrs: u32,
    pad: u32,
    entries: [KvmMsrEntry; N],
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
struct KvmCpuidEntry2 {
    function: u32,
    index: u32,
    flags: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
    padding: [u32; 3],
}

const _: () = {
    assert!(core::mem::size_of::<KvmUserspaceMemoryRegion>() == 32);
    assert!(core::mem::size_of::<KvmDirtyLog>() == 16);
    assert!(core::mem::size_of::<KvmEnableCap>() == 104);
    assert!(core::mem::size_of::<KvmDirtyGfn>() == 16);
    assert!(core::mem::size_of::<KvmRegs>() == 144);
    assert!(core::mem::size_of::<KvmSegment>() == 24);
    assert!(core::mem::size_of::<KvmDtable>() == 16);
    assert!(core::mem::size_of::<KvmSregs>() == 312);
    assert!(core::mem::size_of::<KvmFpu>() == 416);
    assert!(core::mem::size_of::<KvmXsave>() == 4096);
    assert!(core::mem::size_of::<KvmXcrs>() == 392);
    assert!(core::mem::size_of::<KvmMsrEntry>() == 16);
    assert!(core::mem::size_of::<KvmCpuidEntry2>() == 40);
};

// ---------------------------------------------------------------------------
// Direct libc / Linux FFI
// ---------------------------------------------------------------------------

unsafe extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
    fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> c_int;
}

#[inline]
fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[inline]
fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        ENOMEM => PlatformError::OutOfMemory,
        EINVAL => PlatformError::InvalidArgument,
        ENOSYS => PlatformError::Unsupported,
        other => PlatformError::Backend(other),
    }
}

#[inline]
fn current_pid() -> i32 {
    // SAFETY: `SYS_GETPID` takes no arguments and cannot fail.
    unsafe { syscall(SYS_GETPID) as i32 }
}

#[inline]
fn current_tid() -> i32 {
    // SAFETY: `SYS_GETTID` takes no arguments and cannot fail.
    unsafe { syscall(SYS_GETTID) as i32 }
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

#[inline]
fn kvm_ioctl(fd: RawFd, req: c_long, arg: c_long) -> Result<c_long, i32> {
    loop {
        // SAFETY: Caller supplies a valid KVM fd, ioctl request, and argument.
        let rc = unsafe { syscall(SYS_IOCTL, fd as c_long, req, arg) };
        if rc >= 0 {
            return Ok(rc);
        }
        let err = last_errno();
        if err == EINTR {
            continue;
        }
        return Err(err);
    }
}

fn alloc_anon_ram(len: usize) -> Result<usize, PlatformError> {
    // SAFETY: `len` is non-zero and page-aligned; allocates swappable private anonymous memory.
    let ptr = unsafe {
        mmap(
            core::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr == MAP_FAILED {
        return Err(errno_to_platform_error(last_errno()));
    }
    Ok(ptr as usize)
}

fn unmap_ram(base: usize, len: usize) {
    if base != 0 && len != 0 {
        // SAFETY: `(base, len)` was obtained from a successful `mmap` owned by us.
        unsafe {
            let _ = munmap(base as *mut c_void, len);
        }
    }
}

// ---------------------------------------------------------------------------
// KVM CPUID helpers
// ---------------------------------------------------------------------------

fn query_supported_cpuid(kvm_fd: RawFd) -> Result<Vec<KvmCpuidEntry2>, PlatformError> {
    let mut cap = 256usize;
    loop {
        // Header is 8 bytes (`u32 nent`, `u32 padding`), followed by `cap` entries of 40 bytes (5 u64s).
        let mut buf = vec![0u64; 1 + cap * 5];
        buf[0] = cap as u64; // low 32 bits = nent, high 32 bits = padding (0)
        match kvm_ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, buf.as_mut_ptr() as c_long) {
            Ok(_) => {
                let nent = ((buf[0] as u32) as usize).min(cap);
                let mut entries = Vec::with_capacity(nent);
                let entries_ptr =
                    // SAFETY: `buf` has 1 header u64 followed by `cap >= nent` 40-byte entries.
                    unsafe { buf.as_ptr().add(1).cast::<KvmCpuidEntry2>() };
                for i in 0..nent {
                    // SAFETY: `i < nent <= cap`.
                    entries.push(unsafe { core::ptr::read(entries_ptr.add(i)) });
                }
                return Ok(entries);
            }
            Err(E2BIG) if cap < 4096 => {
                cap *= 2;
            }
            Err(err) => return Err(errno_to_platform_error(err)),
        }
    }
}

fn set_vcpu_cpuid(vcpu_fd: RawFd, entries: &[KvmCpuidEntry2]) -> Result<(), PlatformError> {
    let nent = entries.len();
    let mut buf = vec![0u64; 1 + nent * 5];
    buf[0] = nent as u64;
    if nent > 0 {
        // SAFETY: `buf` has space for `nent` `KvmCpuidEntry2` entries immediately after header u64.
        unsafe {
            let dst = buf.as_mut_ptr().add(1).cast::<KvmCpuidEntry2>();
            core::ptr::copy_nonoverlapping(entries.as_ptr(), dst, nent);
        }
    }
    kvm_ioctl(vcpu_fd, KVM_SET_CPUID2, buf.as_ptr() as c_long).map_err(errno_to_platform_error)?;
    Ok(())
}

/// Compute the platform-wide KVM XSAVE layout from host CPUID, `KVM_CAP_XSAVE` /
/// `KVM_CAP_XCRS`, and `KVM_GET_SUPPORTED_CPUID`.
///
/// Intersects host `XCR0`, KVM leaf `0xD.0`, and [`KVM_VECTOR_XCR0`] (x87, SSE, AVX,
/// AVX-512), verifies every retained component's `(offset, len)` matches KVM leaf
/// `0xD` subleaves and fits within [`KVM_XSAVE_MAX_SIZE`], and enforces the
/// architectural AVX-512 all-or-nothing rule.
fn detect_kvm_xsave(has_xsave: bool, has_xcrs: bool, supported: &[KvmCpuidEntry2]) -> HostXsave {
    if !has_xsave || !has_xcrs {
        return HostXsave::fxsave_only();
    }
    let has_cpuid_xsave = supported
        .iter()
        .any(|e| e.function == 0x0000_0001 && (e.ecx & CPUID_LEAF1_ECX_XSAVE) != 0);
    if !has_cpuid_xsave {
        return HostXsave::fxsave_only();
    }
    let has_cpuid_avx = supported
        .iter()
        .any(|e| e.function == 0x0000_0001 && (e.ecx & CPUID_LEAF1_ECX_AVX) != 0);
    let has_cpuid_avx512f = supported.iter().any(|e| {
        e.function == 0x0000_0007 && e.index == 0 && (e.ebx & CPUID_LEAF7_EBX_AVX512F) != 0
    });
    let supported_xcr0 = supported
        .iter()
        .find(|e| e.function == 0x0000_000d && e.index == 0)
        .map(|e| (e.eax as u64) | ((e.edx as u64) << 32))
        .unwrap_or(0);
    let host = HostXsave::detect(KVM_XSAVE_MAX_SIZE);
    if !host.has_header() {
        return HostXsave::fxsave_only();
    }
    let mut allowed = (supported_xcr0 & KVM_VECTOR_XCR0) | XFEATURE_MASK_FPSSE;
    if !has_cpuid_avx {
        allowed &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
    }
    if !has_cpuid_avx512f {
        allowed &= !XFEATURE_MASK_AVX512;
    }
    for i in 2..63u32 {
        let bit = 1u64 << i;
        if (allowed & bit) == 0 {
            continue;
        }
        let kvm_range = supported
            .iter()
            .find(|e| e.function == 0x0000_000d && e.index == i)
            .and_then(|e| {
                let off = e.ebx as usize;
                let len = e.eax as usize;
                (len > 0
                    && off
                        .checked_add(len)
                        .is_some_and(|end| end <= KVM_XSAVE_MAX_SIZE))
                .then_some((off, len))
            });
        if kvm_range.is_none() || kvm_range != host.component_range(bit) {
            allowed &= !bit;
        }
    }
    HostXsave::with_mask(allowed, KVM_XSAVE_MAX_SIZE)
}

/// Standard-format XSAVE area byte size required for `mask` using KVM leaf `0xD` subleaves.
fn xsave_size_for_mask(supported: &[KvmCpuidEntry2], mask: u64) -> u32 {
    let mut size = XSTATE_MIN_SIZE as u32;
    for i in 2..63u32 {
        if (mask & (1u64 << i)) != 0
            && let Some(e) = supported
                .iter()
                .find(|e| e.function == 0x0000_000d && e.index == i)
        {
            size = size.max(e.ebx.saturating_add(e.eax));
        }
    }
    size
}

/// Compacted-format XSAVE area byte size required for `mask` (`CPUID.(0xD, 1).EBX`).
fn xsave_compacted_size_for_mask(supported: &[KvmCpuidEntry2], mask: u64) -> u32 {
    let mut size = XSTATE_MIN_SIZE as u32;
    for i in 2..63u32 {
        if (mask & (1u64 << i)) != 0
            && let Some(e) = supported
                .iter()
                .find(|e| e.function == 0x0000_000d && e.index == i)
        {
            if (e.ecx & (1 << 1)) != 0 {
                size = (size + 63) & !63;
            }
            size = size.saturating_add(e.eax);
        }
    }
    size
}

fn extract_cpu_features(supported: &[KvmCpuidEntry2], xsave: &HostXsave) -> CpuFeatures {
    let (entries, _, _) = build_vcpu_cpuid(supported, xsave, &CpuFeatures::default(), 0);
    let mut f = CpuFeatures::default();
    for e in &entries {
        match (e.function, e.index) {
            (0x0000_0000, _) => {
                f.vendor_id[0..4].copy_from_slice(&e.ebx.to_le_bytes());
                f.vendor_id[4..8].copy_from_slice(&e.edx.to_le_bytes());
                f.vendor_id[8..12].copy_from_slice(&e.ecx.to_le_bytes());
            }
            (0x0000_0001, _) => {
                f.leaf1_ecx = e.ecx;
                f.leaf1_edx = e.edx;
                f.clflush_size = ((e.ebx >> 8) & 0xff) as u8;
            }
            (0x0000_0007, 0) => {
                f.leaf7_ebx = e.ebx;
                f.leaf7_ecx = e.ecx;
                f.leaf7_edx = e.edx;
            }
            (0x0000_0007, 1) => {
                f.leaf7_1_eax = e.eax;
            }
            (0x0000_000d, 0) => {
                f.xcr0 = (e.eax as u64) | ((e.edx as u64) << 32);
            }
            (0x8000_0001, _) => {
                f.ext_leaf1_ecx = e.ecx;
                f.ext_leaf1_edx = e.edx;
            }
            (0x8000_0008, _) => {
                f.phys_addr_bits = (e.eax & 0xff) as u8;
                f.virt_addr_bits = ((e.eax >> 8) & 0xff) as u8;
            }
            _ => {}
        }
    }
    f
}

/// Build masked CPUID entries for a vCPU and return `(entries, enable_osxsave, guest_xcr0)`.
///
/// Passes through vector features (AVX, AVX2, AVX-512) backed by `xsave` and permitted
/// by `mask`, while always hiding `FSGSBASE`, `MPX`, `PKU`/`OSPKE`, `AMX`, `AVX10`, and
/// `APX`. Any caller mask that clears `XSAVE`, `AVX`, `AVX512F`, or the corresponding
/// `xcr0` bits sweeps all dependent CPUID bits and caps leaf `0xD` / `guest_xcr0`
/// consistently so `KVM_GET_XSAVE`/`KVM_SET_XSAVE` and signal frames stay coherent.
fn build_vcpu_cpuid(
    supported: &[KvmCpuidEntry2],
    xsave: &HostXsave,
    mask: &CpuFeatures,
    kvm_vcpu_idx: u32,
) -> (Vec<KvmCpuidEntry2>, bool, u64) {
    let mut entries = supported.to_vec();
    let has_mask = *mask != CpuFeatures::default();
    let platform_has_xsave = xsave.has_header();
    let platform_xcr0 = xsave.user_mask;

    let mut supported_leaf1_edx = 0u32;
    let mut supported_ext1_edx = 0u32;
    for e in supported {
        match (e.function, e.index) {
            (0x0000_0001, _) => supported_leaf1_edx = e.edx,
            (0x8000_0001, _) => supported_ext1_edx = e.edx,
            _ => {}
        }
    }

    let mut guest_leaf1_ecx = 0u32;
    let mut guest_leaf7_ebx = 0u32;
    for e in &mut entries {
        match (e.function, e.index) {
            (0x0000_0000, _) if has_mask && mask.vendor_id != [0u8; 12] => {
                e.ebx = u32::from_le_bytes([
                    mask.vendor_id[0],
                    mask.vendor_id[1],
                    mask.vendor_id[2],
                    mask.vendor_id[3],
                ]);
                e.edx = u32::from_le_bytes([
                    mask.vendor_id[4],
                    mask.vendor_id[5],
                    mask.vendor_id[6],
                    mask.vendor_id[7],
                ]);
                e.ecx = u32::from_le_bytes([
                    mask.vendor_id[8],
                    mask.vendor_id[9],
                    mask.vendor_id[10],
                    mask.vendor_id[11],
                ]);
            }
            (0x0000_0001, _) => {
                // Set per-vCPU initial APIC ID in EBX[31:24].
                e.ebx = (e.ebx & 0x00ff_ffff) | ((kvm_vcpu_idx & 0xff) << 24);
                if has_mask {
                    e.ecx &= mask.leaf1_ecx;
                    e.edx = (e.edx & mask.leaf1_edx) | (supported_leaf1_edx & REQUIRED_LEAF1_EDX);
                    if mask.clflush_size != 0 {
                        e.ebx = (e.ebx & !0x0000_ff00) | ((mask.clflush_size as u32) << 8);
                    }
                }
                if !platform_has_xsave {
                    e.ecx &= !(CPUID_LEAF1_ECX_XSAVE | CPUID_LEAF1_ECX_OSXSAVE);
                }
                if (e.ecx & CPUID_LEAF1_ECX_XSAVE) == 0 {
                    e.ecx &= !CPUID_LEAF1_ECX_OSXSAVE;
                }
                guest_leaf1_ecx = e.ecx;
            }
            (0x0000_0007, 0) => {
                if has_mask {
                    e.ebx &= mask.leaf7_ebx;
                    e.ecx &= mask.leaf7_ecx;
                    e.edx &= mask.leaf7_edx;
                }
                // Always hide FSGSBASE (Ring 3 must not mutate FS.base/GS.base behind `Regs`),
                // MPX, PKU/OSPKE, and AMX.
                e.ebx &= !CPUID_LEAF7_EBX_ALWAYS_STRIP;
                e.ecx &= !CPUID_LEAF7_ECX_ALWAYS_STRIP;
                e.edx &= !CPUID_LEAF7_EDX_ALWAYS_STRIP;
                guest_leaf7_ebx = e.ebx;
            }
            (0x0000_0007, 1) => {
                if has_mask {
                    e.eax &= mask.leaf7_1_eax;
                }
                e.eax &= !CPUID_LEAF7_1_EAX_ALWAYS_STRIP;
                e.edx &= !CPUID_LEAF7_1_EDX_ALWAYS_STRIP;
            }
            (0x8000_0001, _) => {
                if has_mask {
                    e.ecx &= mask.ext_leaf1_ecx;
                    e.edx = (e.edx & mask.ext_leaf1_edx) | (supported_ext1_edx & REQUIRED_EXT1_EDX);
                }
            }
            (0x8000_0008, _) if has_mask => {
                let cur_phys = (e.eax & 0xff) as u8;
                let cur_virt = ((e.eax >> 8) & 0xff) as u8;
                let new_phys = if mask.phys_addr_bits != 0 {
                    cur_phys.min(mask.phys_addr_bits)
                } else {
                    cur_phys
                };
                let new_virt = if mask.virt_addr_bits != 0 {
                    cur_virt.min(mask.virt_addr_bits)
                } else {
                    cur_virt
                };
                e.eax = (e.eax & !0xffff) | (new_phys as u32) | ((new_virt as u32) << 8);
            }
            _ => {}
        }
    }

    // Determine effective `guest_xcr0` and vector tiers by intersecting platform XSAVE
    // capabilities, guest CPUID feature bits, and any caller `mask.xcr0`.
    let guest_has_xsave = platform_has_xsave && (guest_leaf1_ecx & CPUID_LEAF1_ECX_XSAVE) != 0;
    let mut guest_xcr0 = if guest_has_xsave {
        let mut x = platform_xcr0;
        if has_mask && mask.xcr0 != 0 {
            x &= mask.xcr0;
        }
        x | XFEATURE_MASK_FPSSE
    } else {
        XFEATURE_MASK_FPSSE
    };

    let guest_has_avx = guest_has_xsave
        && (guest_leaf1_ecx & CPUID_LEAF1_ECX_AVX) != 0
        && (guest_xcr0 & XFEATURE_MASK_YMM) != 0;
    if !guest_has_avx {
        guest_xcr0 &= !(XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512);
    }

    let guest_has_avx512 = guest_has_avx
        && (guest_leaf7_ebx & CPUID_LEAF7_EBX_AVX512F) != 0
        && (guest_xcr0 & XFEATURE_MASK_AVX512) == XFEATURE_MASK_AVX512;
    if !guest_has_avx512 {
        guest_xcr0 &= !XFEATURE_MASK_AVX512;
    }

    // Dependent-feature sweep: clear any CPUID bit whose required XCR0 tier is absent.
    if !guest_has_avx || !guest_has_avx512 {
        for e in &mut entries {
            match (e.function, e.index) {
                (0x0000_0001, _) if !guest_has_avx => {
                    e.ecx &= !CPUID_LEAF1_ECX_AVX_DEPS;
                }
                (0x0000_0007, 0) => {
                    if !guest_has_avx {
                        e.ebx &= !CPUID_LEAF7_EBX_AVX_DEPS;
                        e.ecx &= !CPUID_LEAF7_ECX_AVX_DEPS;
                    }
                    if !guest_has_avx512 {
                        e.ebx &= !CPUID_LEAF7_EBX_AVX512_DEPS;
                        e.ecx &= !CPUID_LEAF7_ECX_AVX512_DEPS;
                        e.edx &= !CPUID_LEAF7_EDX_AVX512_DEPS;
                    }
                }
                (0x0000_0007, 1) => {
                    if !guest_has_avx {
                        e.eax &= !CPUID_LEAF7_1_EAX_AVX_DEPS;
                        e.edx &= !CPUID_LEAF7_1_EDX_AVX_DEPS;
                    }
                    if !guest_has_avx512 {
                        e.eax &= !CPUID_LEAF7_1_EAX_AVX512_DEPS;
                    }
                }
                (0x8000_0001, _) if !guest_has_avx => {
                    e.ecx &= !CPUID_EXT1_ECX_AVX_DEPS;
                }
                _ => {}
            }
        }
    }

    if guest_has_xsave {
        let std_sz = xsave_size_for_mask(supported, guest_xcr0);
        let compact_sz = xsave_compacted_size_for_mask(supported, guest_xcr0);
        for e in &mut entries {
            if e.function == 0x0000_000d {
                if e.index == 0 {
                    e.eax = guest_xcr0 as u32;
                    e.edx = (guest_xcr0 >> 32) as u32;
                    e.ebx = std_sz;
                    e.ecx = std_sz;
                } else if e.index == 1 {
                    e.ecx = 0;
                    e.edx = 0;
                    if e.ebx != 0 {
                        e.ebx = compact_sz;
                    }
                }
            }
        }
        // Retain only leaf `0xD` component subleaves (`index >= 2`) enabled in `guest_xcr0`.
        entries.retain(|e| {
            !(e.function == 0x0000_000d
                && e.index >= 2
                && (e.index >= 63 || (guest_xcr0 & (1u64 << e.index)) == 0))
        });
    } else {
        entries.retain(|e| e.function != 0x0000_000d);
    }

    (entries, guest_has_xsave, guest_xcr0)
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

    // 1. LSTAR syscall stub at `LSTAR_VA` (`RING0_STUBS_VA + 0`):
    //    `out 0x80, al` (`0xe6 0x80`) -> VM exit with zero register clobber
    //    `sysretq`      (`0x48 0x0f 0x07`) -> fast-path return to Ring 3
    let lstar_code: [u8; 5] = [0xe6, PORT_SYSCALL as u8, 0x48, 0x0f, 0x07];
    // SAFETY: `stubs_host..stubs_host + 5` lies within Slot 0 Page 1.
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
    kvm_run_base: usize,
    kvm_run_size: usize,
}

impl Drop for VcpuNotify {
    fn drop(&mut self) {
        unmap_ram(self.kvm_run_base, self.kvm_run_size);
    }
}

impl VcpuNotify {
    #[inline]
    fn immediate_exit_atomic(&self) -> &AtomicU8 {
        // SAFETY: `self` owns the mapped `struct kvm_run` for `&self`'s lifetime;
        // byte offset 1 is `kvm_run.immediate_exit` (`u8`).
        unsafe { &*((self.kvm_run_base + KVM_RUN_OFF_IMMEDIATE_EXIT) as *const AtomicU8) }
    }
}

struct VcpuExecState {
    /// True iff hardware RIP currently sits at `LSTAR_SYSRET_VA` (`sysretq`) in Ring 0.
    at_sysret_stub: bool,
    /// True iff hardware `CS/SS/DS/ES` are already configured for Ring 3.
    sregs_ring3_synced: bool,
    cached_space: Option<Arc<SpaceHandle>>,
    loaded_space: Option<SpaceId>,
    loaded_tlb_gen: u64,
    /// Cached `%fs`/`%gs` bases and selectors. Refreshed from hardware on `#PF`
    /// (`ioctl_get_sregs`); intentionally not re-read on the single-ioctl syscall
    /// fast path (`FSGSBASE` is disabled and Ring 0 never runs `swapgs`).
    loaded_fs_base: u64,
    loaded_gs_base: u64,
    loaded_fs_sel: u16,
    loaded_gs_sel: u16,
    base_sregs: KvmSregs,
}

struct VcpuDirtyRing {
    base: usize,
    size: usize,
    entries: usize,
    /// Serializes harvesting this vCPU's dirty ring (`fetch_index` + `DIRTY -> RESET`
    /// transitions) across `run()`'s `KVM_EXIT_DIRTY_RING_FULL`, `destroy_vcpu()`,
    /// `set_dirty_tracking(false)`, and `take_dirty()`.
    fetch_index: Mutex<usize>,
}

impl Drop for VcpuDirtyRing {
    fn drop(&mut self) {
        unmap_ram(self.base, self.size);
    }
}

impl VcpuDirtyRing {
    /// Return `true` if the next entry at `fetch_index` is currently marked `DIRTY`.
    fn has_dirty(&self) -> bool {
        let idx = *self
            .fetch_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: `self.base` points to `self.entries` contiguous `KvmDirtyGfn` structs
        // mapped for `&self`'s lifetime, and `idx < self.entries`. Access `flags` via
        // `AtomicU32::from_ptr` without forming `&KvmDirtyGfn` or `&mut KvmDirtyGfn`
        // into kernel-mutated mmap memory.
        let flags = unsafe {
            let entry = (self.base as *mut KvmDirtyGfn).add(idx);
            AtomicU32::from_ptr(core::ptr::addr_of_mut!((*entry).flags)).load(Ordering::Acquire)
        };
        (flags & KVM_DIRTY_GFN_F_MASK) == KVM_DIRTY_GFN_F_DIRTY
    }

    /// Harvest all `DIRTY` entries from this vCPU's ring in sequential order, marking
    /// each `KVM_DIRTY_GFN_F_RESET` and invoking `on_entry(slot_id, page_offset)`.
    /// Returns the number of harvested entries.
    fn harvest<F: FnMut(u32, u64)>(&self, mut on_entry: F) -> usize {
        let mut idx = self
            .fetch_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mask = self.entries - 1;
        let ring_ptr = self.base as *mut KvmDirtyGfn;
        let mut harvested = 0usize;
        loop {
            // SAFETY: `self.base` points to `self.entries` (a power of 2) `KvmDirtyGfn`
            // entries mapped for `&self`'s lifetime, and `*idx < self.entries`. Access
            // `flags` atomically via `AtomicU32::from_ptr`, and read `slot`/`offset`
            // via `read_volatile` only after the `Acquire` load observes `DIRTY`,
            // without ever creating `&KvmDirtyGfn` or `&mut KvmDirtyGfn`.
            let (slot_id, offset) = unsafe {
                let entry = ring_ptr.add(*idx);
                let flags_atom = AtomicU32::from_ptr(core::ptr::addr_of_mut!((*entry).flags));
                let flags = flags_atom.load(Ordering::Acquire);
                if (flags & KVM_DIRTY_GFN_F_MASK) != KVM_DIRTY_GFN_F_DIRTY {
                    break;
                }
                // Low 16 bits of `entry.slot` are the KVM memslot ID (high 16 bits = address space ID).
                let slot_id = core::ptr::read_volatile(core::ptr::addr_of!((*entry).slot)) & 0xffff;
                let offset = core::ptr::read_volatile(core::ptr::addr_of!((*entry).offset));
                flags_atom.store(KVM_DIRTY_GFN_F_RESET, Ordering::Release);
                (slot_id, offset)
            };
            *idx = (*idx + 1) & mask;
            harvested += 1;
            on_entry(slot_id, offset);
        }
        harvested
    }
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
        self.notify.kvm_run_base
    }

    #[inline]
    fn exit_reason(&self) -> u32 {
        // SAFETY: `kvm_run_base` holds a valid `struct kvm_run` and `exec` mutex is held.
        unsafe {
            core::ptr::read_volatile((self.kvm_run_base() + KVM_RUN_OFF_EXIT_REASON) as *const u32)
        }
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
    _kvm_fd: OwnedFd,
    /// Open VM file descriptor (`KVM_CREATE_VM`).
    vm_fd: OwnedFd,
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
        let vm_raw = self.vm_fd.as_raw_fd();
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
fn populate_syscall_regs(regs: &mut Regs, kvm: &KvmRegs, exec: &VcpuExecState) {
    copy_gprs_from_kvm(regs, kvm);
    regs.orig_rax = kvm.rax;
    regs.rip = kvm.rcx;
    regs.eflags = kvm.r11;
    regs.cs = USER_CS;
    regs.ss = USER_DS;
    regs.fs_base = exec.loaded_fs_base;
    regs.gs_base = exec.loaded_gs_base;
    regs.fs = exec.loaded_fs_sel as u64;
    regs.gs = exec.loaded_gs_sel as u64;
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

        // SAFETY: `c"/dev/kvm"` is a static NUL-terminated path.
        let raw_kvm = unsafe { open(c"/dev/kvm".as_ptr(), O_RDWR | O_CLOEXEC) };
        if raw_kvm < 0 {
            let err = last_errno();
            return Err(match err {
                ENOENT | EACCES | EPERM | ENODEV | ENXIO | ENOSYS => PlatformError::Unsupported,
                other => errno_to_platform_error(other),
            });
        }
        // SAFETY: `open` succeeded and returned a fresh owned fd.
        let kvm_fd = unsafe { OwnedFd::from_raw_fd(raw_kvm) };

        let api_ver = kvm_ioctl(kvm_fd.as_raw_fd(), KVM_GET_API_VERSION, 0)
            .map_err(|_| PlatformError::Unsupported)?;
        if api_ver != KVM_API_VERSION {
            return Err(PlatformError::Unsupported);
        }

        let ext_cpuid =
            kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CHECK_EXTENSION, KVM_CAP_EXT_CPUID).unwrap_or(0);
        if ext_cpuid <= 0 {
            return Err(PlatformError::Unsupported);
        }

        let has_immediate_exit = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_IMMEDIATE_EXIT,
        )
        .unwrap_or(0)
            > 0;
        if !has_immediate_exit {
            return Err(PlatformError::Unsupported);
        }

        let nr_memslots =
            kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CHECK_EXTENSION, KVM_CAP_NR_MEMSLOTS).unwrap_or(32);
        let max_memslots = u32::try_from(nr_memslots.max(32)).unwrap_or(u32::MAX);

        let has_xsave =
            kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CHECK_EXTENSION, KVM_CAP_XSAVE).unwrap_or(0) > 0;
        let has_xcrs =
            kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CHECK_EXTENSION, KVM_CAP_XCRS).unwrap_or(0) > 0;
        let has_tsc_offset_ctrl = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_VCPU_ATTRIBUTES,
        )
        .unwrap_or(0)
            > 0;
        let has_readonly_mem = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_READONLY_MEM,
        )
        .unwrap_or(0)
            > 0;
        let sync_regs_cap =
            kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CHECK_EXTENSION, KVM_CAP_SYNC_REGS).unwrap_or(0);
        let dirty_ring_max = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_DIRTY_LOG_RING,
        )
        .unwrap_or(0);

        let vcpu_mmap_size = kvm_ioctl(kvm_fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0)
            .map_err(errno_to_platform_error)?;
        let vcpu_mmap_size = usize::try_from(vcpu_mmap_size)
            .ok()
            .filter(|&n| n >= PAGE_SIZE_USIZE)
            .ok_or(PlatformError::Unsupported)?;

        let has_sync_regs = allow_sync_regs
            && ((sync_regs_cap as u64) & (KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS))
                == (KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS)
            && vcpu_mmap_size >= KVM_RUN_MIN_SYNC_MMAP_SIZE;

        let supported_cpuid = query_supported_cpuid(kvm_fd.as_raw_fd())?;
        let xsave = detect_kvm_xsave(has_xsave, has_xcrs, &supported_cpuid);

        let raw_vm = kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CREATE_VM, 0).map_err(|err| match err {
            ENOSYS | EPERM | EACCES | ENODEV => PlatformError::Unsupported,
            other => errno_to_platform_error(other),
        })?;
        // SAFETY: `KVM_CREATE_VM` succeeded and returned a fresh owned VM fd.
        let vm_fd = unsafe { OwnedFd::from_raw_fd(raw_vm as RawFd) };

        // Configure dirty-page tracking mode on `vm_fd` BEFORE creating any vCPUs.
        let (dirty_mode, dirty_ring_size) = match requested_dirty_mode {
            KvmDirtyMode::LegacyBitmap => (KvmDirtyMode::LegacyBitmap, 0),
            KvmDirtyMode::Auto | KvmDirtyMode::DirtyRing => {
                let candidate_bytes = usize::try_from(dirty_ring_max)
                    .ok()
                    .filter(|&n| n >= PAGE_SIZE_USIZE)
                    .map(|n| {
                        let capped = n.min(DIRTY_RING_PREFERRED_BYTES);
                        (1usize << capped.ilog2()).max(PAGE_SIZE_USIZE)
                    });
                let enabled = candidate_bytes.and_then(|ring_bytes| {
                    let cap = KvmEnableCap {
                        cap: KVM_CAP_DIRTY_LOG_RING as u32,
                        flags: 0,
                        args: [ring_bytes as u64, 0, 0, 0],
                        pad: [0; 64],
                    };
                    kvm_ioctl(
                        vm_fd.as_raw_fd(),
                        KVM_ENABLE_CAP,
                        (&raw const cap) as c_long,
                    )
                    .ok()
                    .map(|_| ring_bytes)
                });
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
        let _ = kvm_ioctl(vm_fd.as_raw_fd(), KVM_SET_TSS_ADDR, KVM_TSS_GPA as c_long);
        let id_map_gpa = KVM_IDENTITY_MAP_GPA;
        let _ = kvm_ioctl(
            vm_fd.as_raw_fd(),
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
            vm_fd.as_raw_fd(),
            KVM_SET_USER_MEMORY_REGION,
            (&raw const sys_mem) as c_long,
        ) {
            unmap_ram(sys_ram_base, SYS_RAM_SIZE);
            return Err(errno_to_platform_error(err));
        }

        // Slot 1: initial 16 MiB page-table arena slab + shared supervisor kernel subtree.
        let mut arena = match PageTableArena::new(vm_fd.as_raw_fd(), 1) {
            Ok(a) => a,
            Err(e) => {
                unregister_sys_ram_slot(vm_fd.as_raw_fd());
                unmap_ram(sys_ram_base, SYS_RAM_SIZE);
                return Err(e);
            }
        };
        let kernel_pdpt_gpa = match build_kernel_pt_subtree(&mut arena, vm_fd.as_raw_fd()) {
            Ok(gpa) => gpa,
            Err(e) => {
                arena.unmap_all_with_vm(vm_fd.as_raw_fd());
                unregister_sys_ram_slot(vm_fd.as_raw_fd());
                unmap_ram(sys_ram_base, SYS_RAM_SIZE);
                return Err(e);
            }
        };

        let has_deferred_slot_ids = Arc::new(AtomicBool::new(false));
        Ok(Self {
            registry,
            pid: current_pid(),
            _kvm_fd: kvm_fd,
            vm_fd,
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
        if harvested > 0 || force_reset {
            kvm_ioctl(self.vm_fd.as_raw_fd(), KVM_RESET_DIRTY_RINGS, 0)
                .map_err(errno_to_platform_error)?;
        }
        Ok(())
    }

    /// Drain and discard all live vCPUs' dirty rings and clear `pending_dirty`
    /// (called after `set_dirty_tracking(false)` turns off `KVM_MEM_LOG_DIRTY_PAGES`).
    fn discard_all_dirty_rings(&self) {
        if self.dirty_mode != KvmDirtyMode::DirtyRing {
            return;
        }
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
        if harvested > 0 {
            let _ = kvm_ioctl(self.vm_fd.as_raw_fd(), KVM_RESET_DIRTY_RINGS, 0);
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
        regs.fs_base = exec.loaded_fs_base;
        regs.gs_base = exec.loaded_gs_base;
        regs.fs = exec.loaded_fs_sel as u64;
        regs.gs = exec.loaded_gs_sel as u64;
        self.exception_exit(vcpu, exec, vec, err_code, regs)
    }

    /// Map exception `vec` raised by the Ring-3 instruction at `regs.rip` to its `Exit`.
    fn exception_exit(
        &self,
        vcpu: &Vcpu,
        exec: &mut VcpuExecState,
        vec: u8,
        err_code: u64,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let user_rip = regs.rip;
        exec.at_sysret_stub = false;
        exec.sregs_ring3_synced = false;

        match vec {
            // `#PF`: exact hardware error code bit 4 = instruction fetch, bit 1 = write, else read.
            14 => {
                let sregs = vcpu.ioctl_get_sregs()?;
                // Refresh cached `%fs`/`%gs` bases and selectors from hardware while we
                // already have `sregs` in hand (catches Ring-3 `mov fs/gs, ax` reloads).
                exec.loaded_fs_base = sregs.fs.base;
                exec.loaded_gs_base = sregs.gs.base;
                exec.loaded_fs_sel = sregs.fs.selector;
                exec.loaded_gs_sel = sregs.gs.selector;
                regs.fs_base = sregs.fs.base;
                regs.gs_base = sregs.gs.base;
                regs.fs = sregs.fs.selector as u64;
                regs.gs = sregs.gs.selector as u64;
                let access = if (err_code & 0x10) != 0 {
                    Access::EXEC
                } else if (err_code & 0x02) != 0 {
                    Access::WRITE
                } else {
                    Access::READ
                };
                Ok(Exit::Fault {
                    addr: sregs.cr2,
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
        let kvm_regs = vcpu.ioctl_get_regs()?;

        // Check whether the async interruption caught the vCPU inside our
        // 3-instruction Ring-0 stub space (`>= KERNEL_VA_BASE`).
        if kvm_regs.rip == LSTAR_VA {
            // Guest completed `syscall` and entered Ring 0, right before `out 0x80, al`.
            // Leave `kick_pending` latched (if set) so the caller handles this syscall
            // first and observes `Exit::Kicked` on the next `run`.
            exec.at_sysret_stub = false;
            exec.sregs_ring3_synced = false;
            populate_syscall_regs(regs, &kvm_regs, exec);
            return Ok(Some(Exit::Syscall));
        }

        if kvm_regs.rip == LSTAR_SYSRET_VA {
            // Interrupted right before `sysretq` returned to Ring 3. Logical user
            // state is still in `rcx` (rip) and `r11` (eflags), while `rax` holds
            // the post-syscall return value — do NOT clobber `orig_rax` with it.
            exec.at_sysret_stub = true;
            exec.sregs_ring3_synced = false;
            copy_gprs_from_kvm(regs, &kvm_regs);
            regs.orig_rax = u64::MAX;
            regs.rip = kvm_regs.rcx;
            regs.eflags = kvm_regs.r11;
            regs.cs = USER_CS;
            regs.ss = USER_DS;
            regs.fs_base = exec.loaded_fs_base;
            regs.gs_base = exec.loaded_gs_base;
            regs.fs = exec.loaded_fs_sel as u64;
            regs.gs = exec.loaded_gs_sel as u64;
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
            regs.fs_base = exec.loaded_fs_base;
            regs.gs_base = exec.loaded_gs_base;
            regs.fs = exec.loaded_fs_sel as u64;
            regs.gs = exec.loaded_gs_sel as u64;
            exec.at_sysret_stub = false;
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
            let exit = self.decode_exception(vcpu, exec, vec, &kvm_regs, regs)?;
            return Ok(Some(exit));
        }

        // Normal Ring-3 interruption.
        copy_gprs_from_kvm(regs, &kvm_regs);
        regs.rip = kvm_regs.rip;
        regs.eflags = kvm_regs.rflags;
        regs.cs = USER_CS;
        regs.ss = USER_DS;
        regs.orig_rax = u64::MAX;
        regs.fs_base = exec.loaded_fs_base;
        regs.gs_base = exec.loaded_gs_base;
        regs.fs = exec.loaded_fs_sel as u64;
        regs.gs = exec.loaded_gs_sel as u64;
        exec.at_sysret_stub = false;

        if let Some((vec, err_code)) = vcpu.take_queued_exception()? {
            return self
                .exception_exit(vcpu, exec, vec, err_code, regs)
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
        let vm_raw = self.vm_fd.as_raw_fd();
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
            ms.release_page_counts(self.vm_fd.as_raw_fd(), &self.registry, &counts);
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

        let raw_vcpu = match kvm_ioctl(
            self.vm_fd.as_raw_fd(),
            KVM_CREATE_VCPU,
            kvm_vcpu_idx as c_long,
        ) {
            Ok(fd) => fd as RawFd,
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        };
        // SAFETY: `KVM_CREATE_VCPU` succeeded and returned a fresh owned vCPU fd.
        let vcpu_fd = unsafe { OwnedFd::from_raw_fd(raw_vcpu) };

        // Map `struct kvm_run` shared page(s) and immediately hand ownership to
        // `VcpuNotify` so every error path and concurrent `kick`/`shootdown`
        // keeps the mapping live and unmaps it deterministically on `Drop`.
        // SAFETY: `vcpu_fd` is a valid KVM vCPU fd and `vcpu_mmap_size` came from `KVM_GET_VCPU_MMAP_SIZE`.
        let run_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                self.vcpu_mmap_size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                vcpu_fd.as_raw_fd(),
                0,
            )
        };
        if run_ptr == MAP_FAILED {
            let err = last_errno();
            release_page();
            return Err(errno_to_platform_error(err));
        }
        let notify = Arc::new(VcpuNotify {
            active_space: AtomicU64::new(0),
            running_tlb_gen: AtomicU64::new(0),
            run_tid: AtomicI32::new(0),
            kick_pending: AtomicBool::new(false),
            shootdown_pending: AtomicBool::new(false),
            destroyed: AtomicBool::new(false),
            kvm_run_base: run_ptr as usize,
            kvm_run_size: self.vcpu_mmap_size,
        });

        let dirty_ring = if self.dirty_mode == KvmDirtyMode::DirtyRing {
            let ring_offset = (KVM_DIRTY_LOG_PAGE_OFFSET * PAGE_SIZE_USIZE) as i64;
            // SAFETY: `vcpu_fd` is a valid KVM vCPU fd on a VM with `KVM_CAP_DIRTY_LOG_RING`
            // enabled at `self.dirty_ring_size` bytes; `ring_offset` is `KVM_DIRTY_LOG_PAGE_OFFSET * PAGE_SIZE`.
            let ring_ptr = unsafe {
                mmap(
                    core::ptr::null_mut(),
                    self.dirty_ring_size,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    vcpu_fd.as_raw_fd(),
                    ring_offset,
                )
            };
            if ring_ptr == MAP_FAILED {
                let err = last_errno();
                release_page();
                return Err(errno_to_platform_error(err));
            }
            Some(VcpuDirtyRing {
                base: ring_ptr as usize,
                size: self.dirty_ring_size,
                entries: self.dirty_ring_size / core::mem::size_of::<KvmDirtyGfn>(),
                fetch_index: Mutex::new(0),
            })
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

        // Configure SYSCALL/SYSRET MSRs (`STAR`, `LSTAR`, `CSTAR`, `SFMASK`).
        let msrs = KvmMsrs {
            nmsrs: 4,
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
            ],
        };
        if let Err(err) = kvm_ioctl(
            vcpu_fd.as_raw_fd(),
            KVM_SET_MSRS,
            (&raw const msrs) as c_long,
        ) {
            release_page();
            return Err(errno_to_platform_error(err));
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
        base_sregs.ds = user_ds_segment(USER_DS as u16, 0);
        base_sregs.es = user_ds_segment(USER_DS as u16, 0);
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
                sregs_ring3_synced: false,
                cached_space: None,
                loaded_space: None,
                loaded_tlb_gen: 0,
                loaded_fs_base: 0,
                loaded_gs_base: 0,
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
                self.vm_fd.as_raw_fd(),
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

        let vm_raw = self.vm_fd.as_raw_fd();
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
            ms.release_page_counts(self.vm_fd.as_raw_fd(), &self.registry, &release_counts);
        }

        map_res
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(at)?;

        let vm_raw = self.vm_fd.as_raw_fd();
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

        let vm_raw = self.vm_fd.as_raw_fd();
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
            ms.release_page_counts(self.vm_fd.as_raw_fd(), &self.registry, &counts);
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
            // advancing `rip` by +2 if an untrusted caller sets `regs.rip == LSTAR_VA`
            // (matching `vcpu->arch.pio.linear_rip`) immediately after `KVM_EXIT_IO`.
            if regs.rip >= KERNEL_VA_BASE {
                regs.orig_rax = u64::MAX;
                regs.cs = USER_CS;
                regs.ss = USER_DS;
                exec.at_sysret_stub = false;
                exec.sregs_ring3_synced = false;
                return Ok(Exit::Fault {
                    addr: regs.rip,
                    access: Access::EXEC,
                });
            }

            let cur_gen = space_handle.tlb_gen.load(Ordering::Acquire);
            let user_rflags = sanitize_user_rflags(regs.eflags);
            let fs_sel = regs.fs as u16;
            let gs_sel = regs.gs as u16;

            let need_tlb_flush = exec.loaded_space != Some(space) || exec.loaded_tlb_gen != cur_gen;

            let sregs_unchanged = !need_tlb_flush
                && exec.loaded_fs_base == regs.fs_base
                && exec.loaded_gs_base == regs.gs_base
                && exec.loaded_fs_sel == fs_sel
                && exec.loaded_gs_sel == gs_sel;

            // 2. Fast-path syscall resume via `sysretq` (zero `KVM_SET_SREGS` ioctl!):
            //    Safe whenever vCPU is parked at `LSTAR + 2` (`sysretq`), `sregs`
            //    are unchanged, `rip` is strictly canonical user space, and the
            //    caller did not independently modify `rip`/`rcx`/`eflags`/`r11` or set `TF`/`RF`.
            let use_sysret_fast_path = exec.at_sysret_stub
                && sregs_unchanged
                && regs.rip < CANONICAL_USER_MAX
                && regs.rcx == regs.rip
                && regs.r11 == user_rflags
                && (user_rflags & (eflags::TF | eflags::RF)) == 0;

            let need_sregs_sync = !use_sysret_fast_path
                && (need_tlb_flush || !exec.sregs_ring3_synced || !sregs_unchanged);

            let entry_kvm_regs = if use_sysret_fast_path {
                // Keep Ring-0 `rflags = FIXED (0x2)` for the single `sysretq`;
                // `sysretq` loads Ring-3 `RIP = RCX` and `RFLAGS = R11`.
                let mut kr = user_regs_to_kvm_regs(regs, LSTAR_SYSRET_VA, eflags::FIXED);
                kr.rcx = regs.rip;
                kr.r11 = user_rflags;
                kr
            } else if need_tlb_flush {
                // Architectural hardware TLB flush via Ring-0 `mov rax, cr3; mov cr3, rax;
                // pop rax; iretq` (zero extra VM exits; guarantees guest TLB invalidation
                // even when KVM skips flushing unchanged `CR3` in `KVM_SET_SREGS`).
                let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
                let rsp0_va = KERNEL_VA_BASE + ((vcpu.sys_page_idx as u64) + 1) * PAGE_SIZE;
                write_u64_le(page_host, PAGE_SIZE_USIZE - 8, USER_DS);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 16, regs.rsp);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 24, user_rflags);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 32, USER_CS);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 40, regs.rip);
                write_u64_le(page_host, PAGE_SIZE_USIZE - 48, regs.rax);
                let mut kr = user_regs_to_kvm_regs(regs, TLB_FLUSH_STUB_VA, eflags::FIXED);
                kr.rsp = rsp0_va - 48;
                kr
            } else {
                user_regs_to_kvm_regs(regs, regs.rip, user_rflags)
            };

            let mut entry_sregs = exec.base_sregs;
            if need_sregs_sync {
                exec.base_sregs.cr3 = space_handle.pml4_gpa;
                exec.base_sregs.fs = user_ds_segment(fs_sel, regs.fs_base);
                exec.base_sregs.gs = user_ds_segment(gs_sel, regs.gs_base);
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
                    exec.sregs_ring3_synced = false;
                    exec.loaded_space = None;
                    exec.loaded_tlb_gen = 0;
                    vcpu.ioctl_set_sregs(&entry_sregs)?;
                }
                if let Err(e) = vcpu.ioctl_set_regs(&entry_kvm_regs) {
                    exec.at_sysret_stub = false;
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
                        return Err(PlatformError::InvalidArgument);
                    }
                    if resuming_dirty_ring {
                        match self.handle_async_exit(&vcpu, &mut exec, regs) {
                            Ok(Some(exit)) => return Ok(exit),
                            Ok(None) => continue 'outer,
                            Err(e) => {
                                exec.at_sysret_stub = false;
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
                            vcpu.set_dirty_regs(0);
                            if vcpu.notify.kick_pending.swap(false, Ordering::AcqRel) {
                                return Ok(Exit::Kicked);
                            }
                            continue 'outer;
                        }
                        if !resuming_dirty_ring && need_sregs_sync {
                            exec.loaded_space = Some(space);
                            exec.loaded_tlb_gen = cur_gen;
                            exec.loaded_fs_base = regs.fs_base;
                            exec.loaded_gs_base = regs.gs_base;
                            exec.loaded_fs_sel = fs_sel;
                            exec.loaded_gs_sel = gs_sel;
                        }
                        match self.handle_async_exit(&vcpu, &mut exec, regs) {
                            Ok(Some(exit)) => return Ok(exit),
                            Ok(None) => continue 'outer,
                            Err(e) => {
                                exec.at_sysret_stub = false;
                                exec.sregs_ring3_synced = false;
                                exec.loaded_space = None;
                                exec.loaded_tlb_gen = 0;
                                return Err(e);
                            }
                        }
                    }
                    exec.at_sysret_stub = false;
                    exec.sregs_ring3_synced = false;
                    exec.loaded_space = None;
                    exec.loaded_tlb_gen = 0;
                    return Err(errno_to_platform_error(err));
                }

                // KVM executed `sync_regs` and ran the guest. Commit `sregs` cache state.
                if !resuming_dirty_ring && need_sregs_sync {
                    exec.loaded_space = Some(space);
                    exec.loaded_tlb_gen = cur_gen;
                    exec.loaded_fs_base = regs.fs_base;
                    exec.loaded_gs_base = regs.gs_base;
                    exec.loaded_fs_sel = fs_sel;
                    exec.loaded_gs_sel = gs_sel;
                }

                let exit_reason = vcpu.exit_reason();
                match exit_reason {
                    KVM_EXIT_IO => {
                        let port = vcpu.io_port();
                        let kvm_regs = if self.has_sync_regs {
                            vcpu.read_sync_regs()
                        } else {
                            vcpu.ioctl_get_regs()?
                        };

                        if port == PORT_SYSCALL {
                            exec.at_sysret_stub = true;
                            exec.sregs_ring3_synced = false;
                            populate_syscall_regs(regs, &kvm_regs, &exec);
                            return Ok(Exit::Syscall);
                        }

                        if (PORT_EXC_BASE..PORT_EXC_BASE + NUM_EXC_VECTORS as u16).contains(&port) {
                            let vec = (port - PORT_EXC_BASE) as u8;
                            return self.decode_exception(&vcpu, &mut exec, vec, &kvm_regs, regs);
                        }

                        exec.at_sysret_stub = false;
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
                            exec.sregs_ring3_synced = false;
                            exec.loaded_space = None;
                            exec.loaded_tlb_gen = 0;
                            return Err(e);
                        }
                    },
                    KVM_EXIT_MMIO => {
                        exec.at_sysret_stub = false;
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
                        exec.sregs_ring3_synced = false;
                        exec.loaded_space = None;
                        exec.loaded_tlb_gen = 0;
                        return Err(PlatformError::Backend(EIO));
                    }
                    _ => {
                        exec.at_sysret_stub = false;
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

        let vm_raw = self.vm_fd.as_raw_fd();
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

        let vm_raw = self.vm_fd.as_raw_fd();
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
    fn take_dirty_ring(&self) -> Option<DirtyFrames> {
        // Snapshot already-deferred slot IDs BEFORE harvesting vCPU rings (no
        // other locks held, respecting `vcpu_table -> memslots -> dirty_ring`).
        let deferred_guard = DeferredSlotGuard::take(self);

        // Fast path for clean passes: check if any vCPU ring has a dirty entry
        // without acquiring `memslots` or issuing any KVM ioctl.
        let mut need_harvest = !deferred_guard.is_empty();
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
        } else if !self.dirty_tracking.load(Ordering::Acquire) {
            return None;
        }

        let reset_ok = if total_harvested > 0 {
            kvm_ioctl(self.vm_fd.as_raw_fd(), KVM_RESET_DIRTY_RINGS, 0).is_ok()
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

        let ranges = coalesce_dirty_pages(dirty_pages);
        Some(DirtyFrames { ranges })
    }
}
