//! System RAM (Slot 0) layout, Ring-0 trap/stub setup, segment builders, and
//! process-wide `SIGUSR1` kick handler for Linux x86-64 `KvmPlatform`.

use core::arch::naked_asm;
use core::ffi::{c_int, c_long};
use std::sync::OnceLock;

use rvisor_kernel_abi::signal::{KernelSigAction, SA_RESTORER, SIGSET_SIZE, SIGUSR1, SigSet};
use rvisor_kernel_arch::x86_64::{PAGE_SIZE, USER_CS, USER32_CS, eflags};
use rvisor_kernel_core::PlatformError;

use super::super::sys::{errno_to_platform_error, last_errno, syscall};
use super::uapi::KvmSegment;

// ---------------------------------------------------------------------------
// Linux x86-64 syscall constants
// ---------------------------------------------------------------------------

const SYS_RT_SIGACTION: c_long = 13;
pub(super) const SYS_IOCTL: c_long = 16;

// ---------------------------------------------------------------------------
// x86-64 architectural & Slot-0 layout constants
// ---------------------------------------------------------------------------

pub(super) const PAGE_SIZE_USIZE: usize = PAGE_SIZE as usize;

/// High canonical supervisor-only kernel virtual address base (`PML4[256]`),
/// strictly outside Ring-3 canonical user space `[0, 0x0000_8000_0000_0000)`.
pub(super) const KERNEL_VA_BASE: u64 = 0xffff_8000_0000_0000;
pub(super) const KERNEL_PML4_INDEX: usize = 256;

/// Slot 0 (System RAM): 2 MiB at GPA 0.
/// - Page 0 (`+0x0000`): shared 4 KiB IDT (256 × 16-byte interrupt gates)
/// - Page 1 (`+0x1000`): shared Ring-0 syscall + exception hypercall stubs
/// - Pages 2..512 (`+0x2000..+0x20_0000`): per-vCPU GDT + 64-bit TSS + Ring-0 stack
pub(super) const SYS_RAM_SLOT_ID: u32 = 0;
pub(super) const SYS_RAM_GPA: u64 = 0x0000_0000;
pub(super) const SYS_RAM_SIZE: usize = 2 * 1024 * 1024;
pub(super) const SYS_RAM_PAGES: usize = SYS_RAM_SIZE / PAGE_SIZE_USIZE;
pub(super) const SYS_RAM_FIRST_VCPU_PAGE: usize = 2;

pub(super) const IDT_VA: u64 = KERNEL_VA_BASE;
pub(super) const RING0_STUBS_VA: u64 = KERNEL_VA_BASE + PAGE_SIZE;
pub(super) const LSTAR_VA: u64 = RING0_STUBS_VA;
pub(super) const LSTAR_SWAPGS_ENTER_END: u64 = 0x03;
pub(super) const LSTAR_CLOBBER_START: u64 = 0x3e;
pub(super) const LSTAR_SWAPGS_EXIT_OFF: u64 = 0x87;
pub(super) const LSTAR_OUT_OFF: u64 = 0x8a;
/// Offset of `sysretq` immediately after `out 0x80, al` (`0xe6 0x80`).
pub(super) const LSTAR_SYSRET_VA: u64 = LSTAR_VA + 0x8c;
/// Ring-0 architectural TLB-flush + Ring-3 return stub (`mov rax, cr3; mov cr3, rax; pop rax; iretq`).
pub(super) const TLB_FLUSH_STUB_OFFSET: usize = 0xa0;
pub(super) const TLB_FLUSH_STUB_VA: u64 = RING0_STUBS_VA + TLB_FLUSH_STUB_OFFSET as u64;
pub(super) const TLB_FLUSH_STUB_LEN: u64 = 9;
pub(super) const TLB_FLUSH_POP_RAX_OFF: u64 = 6;
pub(super) const IDT_STUB_OFFSET: usize = 0xc0;
pub(super) const IDT_STUB_BASE_VA: u64 = RING0_STUBS_VA + IDT_STUB_OFFSET as u64;
pub(super) const IDT_STUB_STRIDE: u64 = 4;
pub(super) const NUM_EXC_VECTORS: usize = 32;

pub(super) const PORT_SYSCALL: u16 = 0x80;
pub(super) const PORT_EXC_BASE: u16 = 0x90;

/// Per-vCPU page offsets inside Slot 0.
pub(super) const VCPU_GDT_OFFSET: usize = 0x000;
pub(super) const VCPU_TSS_OFFSET: usize = 0x100;
pub(super) const VCPU_SCRATCH_OFFSET: usize = 0x200;

#[inline]
pub(super) const fn vcpu_scratch_va(sys_page_idx: usize) -> u64 {
    KERNEL_VA_BASE + (sys_page_idx as u64) * PAGE_SIZE + VCPU_SCRATCH_OFFSET as u64
}

pub(super) const SCRATCH_OFF_RAX: usize = 0x00;
pub(super) const SCRATCH_OFF_RCX: usize = 0x08;
pub(super) const SCRATCH_OFF_RDX: usize = 0x10;
pub(super) const SCRATCH_OFF_FS_BASE: usize = 0x18;
pub(super) const SCRATCH_OFF_GS_BASE: usize = 0x20;
pub(super) const SCRATCH_OFF_DS_SEL: usize = 0x28;
pub(super) const KVM_VCPUEVENT_VALID_NMI_PENDING: u32 = 1 << 0;
pub(super) const KVM_VCPUEVENT_VALID_SHADOW: u32 = 1 << 2;
pub(super) const DR6_FIXED_1: u64 = 0xffff_0ff0;
pub(super) const DR7_FIXED_1: u64 = 0x0400;
pub(super) const VCPU_TSS_SIZE: usize = 104;
pub(super) const VCPU_GDT_ENTRIES: usize = 9;
pub(super) const VCPU_GDT_LIMIT: u16 = (VCPU_GDT_ENTRIES * 8 - 1) as u16;
pub(super) const VCPU_TSS_LIMIT: u32 = (VCPU_TSS_SIZE - 1) as u32;

pub(super) const KERNEL_CS_SEL: u16 = 0x08;
pub(super) const KERNEL_DS_SEL: u16 = 0x10;
pub(super) const TSS_SEL: u16 = 0x38;

/// Intel VMX legacy real-mode TSS & identity-map addresses placed inside the
/// reserved x86 MMIO hole below 4 GiB, never colliding with RAM memslots.
pub(super) const KVM_IDENTITY_MAP_GPA: u64 = 0xfffb_c000;
pub(super) const KVM_TSS_GPA: u64 = 0xfffb_d000;

// Control registers & EFER.
const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_AM: u64 = 1 << 18;
const CR0_PG: u64 = 1 << 31;
pub(super) const GUEST_CR0: u64 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_AM | CR0_PG;

const CR4_PAE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
pub(super) const CR4_OSXSAVE: u64 = 1 << 18;
pub(super) const GUEST_CR4_BASE: u64 = CR4_PAE | CR4_OSFXSR | CR4_OSXMMEXCPT;

const EFER_SCE: u64 = 1 << 0;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;
const EFER_NXE: u64 = 1 << 11;
pub(super) const GUEST_EFER: u64 = EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE;

// MSRs.
pub(super) const MSR_STAR: u32 = 0xc000_0081;
pub(super) const MSR_LSTAR: u32 = 0xc000_0082;
pub(super) const MSR_CSTAR: u32 = 0xc000_0083;
pub(super) const MSR_SFMASK: u32 = 0xc000_0084;
pub(super) const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;

/// `MSR_STAR`: `SYSCALL` loads `CS = 0x08, SS = 0x10`; `SYSRETQ` loads
/// `SS = (0x23 + 8) | 3 = 0x2b (USER_DS)`, `CS = (0x23 + 16) | 3 = 0x33 (USER_CS)`.
pub(super) const GUEST_MSR_STAR: u64 = (USER32_CS << 48) | ((KERNEL_CS_SEL as u64) << 32);
pub(super) const GUEST_MSR_SFMASK: u64 =
    eflags::IF | eflags::DF | eflags::TF | eflags::NT | eflags::RF | eflags::AC | eflags::IOPL;

/// Allowed Ring-3 `RFLAGS` bits (never permits `IOPL`, `NT`, `VM`, `VIF`, `VIP`).
pub(super) const USER_RFLAGS_MASK: u64 = eflags::CF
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

// ---------------------------------------------------------------------------
// Kick signal & host PID/TID helpers
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn current_pid() -> i32 {
    crate::sys::getpid()
}

#[inline]
pub(super) fn current_tid() -> i32 {
    crate::sys::gettid()
}

#[inline]
pub(super) fn send_kick_signal(pid: i32, tid: i32) {
    let _ = crate::sys::tgkill(pid, tid, SIGUSR1);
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
/// Host threads executing [`rvisor_kernel_core::Platform::run`] must keep
/// `SIGUSR1` unblocked in their thread signal mask.
pub(super) fn ensure_kick_signal_handler() -> Result<(), PlatformError> {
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
// Raw host-memory accessors for Slot 0 / backing pages
// ---------------------------------------------------------------------------

/// Write a little-endian `u16` to `base + off`.
///
/// # Safety
/// Caller must guarantee `[base + off .. base + off + 2)` is mapped, writable,
/// and free of concurrent unsynchronized accesses.
pub(super) unsafe fn write_u16_le(base: usize, off: usize, val: u16) {
    // SAFETY: Guaranteed by caller contract.
    unsafe {
        core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 2);
    }
}

/// Write a little-endian `u32` to `base + off`.
///
/// # Safety
/// Caller must guarantee `[base + off .. base + off + 4)` is mapped, writable,
/// and free of concurrent unsynchronized accesses.
pub(super) unsafe fn write_u32_le(base: usize, off: usize, val: u32) {
    // SAFETY: Guaranteed by caller contract.
    unsafe {
        core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 4);
    }
}

/// Write a little-endian `u64` to `base + off`.
///
/// # Safety
/// Caller must guarantee `[base + off .. base + off + 8)` is mapped, writable,
/// and free of concurrent unsynchronized accesses.
pub(super) unsafe fn write_u64_le(base: usize, off: usize, val: u64) {
    // SAFETY: Guaranteed by caller contract.
    unsafe {
        core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 8);
    }
}

/// Read a little-endian `u64` from `base + off`.
///
/// # Safety
/// Caller must guarantee `[base + off .. base + off + 8)` is mapped, readable,
/// and free of concurrent unsynchronized writes.
pub(super) unsafe fn read_u64_le(base: usize, off: usize) -> u64 {
    let mut bytes = [0u8; 8];
    // SAFETY: Guaranteed by caller contract.
    unsafe {
        core::ptr::copy_nonoverlapping((base + off) as *const u8, bytes.as_mut_ptr(), 8);
    }
    u64::from_le_bytes(bytes)
}

// ---------------------------------------------------------------------------
// GDT / IDT / TSS / Ring-0 stub initialization in Slot 0
// ---------------------------------------------------------------------------

/// Populate Page 0 (IDT) and Page 1 (Ring-0 LSTAR + IDT hypercall stubs) of Slot 0.
pub(super) fn init_sys_ram_shared_pages(sys_ram_base: usize) {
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
        // SAFETY: `gate_off + 16 <= NUM_EXC_VECTORS * 16 == 512 < PAGE_SIZE_USIZE` in Slot 0 Page 0,
        // initialized exclusively before publishing Slot 0 to KVM.
        unsafe {
            write_u16_le(idt_host, gate_off, stub_va as u16);
            write_u16_le(idt_host, gate_off + 2, KERNEL_CS_SEL);
            *((idt_host + gate_off + 4) as *mut u8) = 0; // IST = 0
            *((idt_host + gate_off + 5) as *mut u8) = type_attr;
            write_u16_le(idt_host, gate_off + 6, (stub_va >> 16) as u16);
            write_u32_le(idt_host, gate_off + 8, (stub_va >> 32) as u32);
            write_u32_le(idt_host, gate_off + 12, 0);
        }
    }
}

/// Populate a per-vCPU page inside Slot 0 (`page_idx in 2..512`) with its own
/// GDT (including 16-byte 64-bit TSS descriptor) and 64-bit TSS (`RSP0 = page top`).
pub(super) fn init_vcpu_sys_page(sys_ram_base: usize, page_idx: usize) {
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

    // SAFETY: `page_host` is a freshly allocated per-vCPU page inside Slot 0 not yet visible
    // to any vCPU; GDT (`0x000..0x048`) and TSS (`0x100..0x168`) lie within the 4 KiB page.
    unsafe {
        for (i, &desc) in gdt.iter().enumerate() {
            write_u64_le(page_host, VCPU_GDT_OFFSET + i * 8, desc);
        }

        // 64-bit TSS: `rsp0` at offset 4, `iomap_base = 104` at offset 102 (disables I/O bitmap).
        write_u64_le(page_host, VCPU_TSS_OFFSET + 4, rsp0_va);
        write_u16_le(page_host, VCPU_TSS_OFFSET + 102, VCPU_TSS_SIZE as u16);
    }
}

#[inline]
pub(super) const fn kernel_cs_segment() -> KvmSegment {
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
pub(super) const fn kernel_ds_segment() -> KvmSegment {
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
pub(super) const fn user_cs_segment() -> KvmSegment {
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
pub(super) const fn user_ds_segment(selector: u16, base: u64) -> KvmSegment {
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
pub(super) const fn user_data_segment(raw: u64, base: u64) -> KvmSegment {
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
pub(super) const fn tss_segment(tss_va: u64) -> KvmSegment {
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
pub(super) const fn unusable_ldt_segment() -> KvmSegment {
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
