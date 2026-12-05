//! Linux x86-64 KVM UAPI ioctl numbers, capability IDs, and ABI structures.
//!
//! Covers x86-64-specific KVM interfaces including general and special registers,
//! FPU/XSAVE, XCRs, MSRs, CPUID, vCPU events, and `kvm_run` sync-register offsets.

use core::ffi::c_long;

use rvisor_kernel_arch::x86_64::FpState;

// ---------------------------------------------------------------------------
// KVM UAPI constants (verified against `/usr/include/linux/kvm.h` & `asm/kvm.h`)
// ---------------------------------------------------------------------------

pub(super) const KVM_GET_MSR_INDEX_LIST: c_long = 0xc004_ae02;
pub(super) const KVM_GET_SUPPORTED_CPUID: c_long = 0xc008_ae05;

pub(super) const KVM_SET_TSS_ADDR: c_long = 0xae47;
pub(super) const KVM_SET_IDENTITY_MAP_ADDR: c_long = 0x4008_ae48;
pub(super) const KVM_CREATE_IRQCHIP: c_long = 0xae60;
pub(super) const KVM_GET_IRQCHIP: c_long = 0xc208_ae62;
pub(super) const KVM_SET_IRQCHIP: c_long = 0x8208_ae63;
pub(super) const KVM_CREATE_PIT2: c_long = 0x4040_ae77;
pub(super) const KVM_SET_CLOCK: c_long = 0x4030_ae7b;
pub(super) const KVM_GET_CLOCK: c_long = 0x8030_ae7c;
pub(super) const KVM_GET_PIT2: c_long = 0x8070_ae9f;
pub(super) const KVM_SET_PIT2: c_long = 0x4070_aea0;

pub(super) const KVM_PIT_SPEAKER_DUMMY: u32 = 1;
pub(super) const KVM_CPUID_FLAG_SIGNIFIES_INDEX: u32 = 1 << 0;
pub(super) const KVM_IRQCHIP_PIC_MASTER: u32 = 0;
pub(super) const KVM_IRQCHIP_PIC_SLAVE: u32 = 1;
pub(super) const KVM_IRQCHIP_IOAPIC: u32 = 2;

pub(super) const KVM_GET_REGS: c_long = 0x8090_ae81;
pub(super) const KVM_SET_REGS: c_long = 0x4090_ae82;
pub(super) const KVM_GET_SREGS: c_long = 0x8138_ae83;
pub(super) const KVM_SET_SREGS: c_long = 0x4138_ae84;
pub(super) const KVM_GET_MSRS: c_long = 0xc008_ae88;
pub(super) const KVM_SET_MSRS: c_long = 0x4008_ae89;
pub(super) const KVM_GET_FPU: c_long = 0x81a0_ae8c;
pub(super) const KVM_SET_FPU: c_long = 0x41a0_ae8d;
pub(super) const KVM_GET_LAPIC: c_long = 0x8400_ae8e;
pub(super) const KVM_SET_LAPIC: c_long = 0x4400_ae8f;
pub(super) const KVM_SET_CPUID2: c_long = 0x4008_ae90;
pub(super) const KVM_GET_VCPU_EVENTS: c_long = 0x8040_ae9f;
pub(super) const KVM_SET_VCPU_EVENTS: c_long = 0x4040_aea0;
pub(super) const KVM_GET_DEBUGREGS: c_long = 0x8080_aea1;
pub(super) const KVM_SET_DEBUGREGS: c_long = 0x4080_aea2;
pub(super) const KVM_GET_XSAVE: c_long = 0x9000_aea4;
pub(super) const KVM_SET_XSAVE: c_long = 0x5000_aea5;
pub(super) const KVM_SET_TSC_KHZ: c_long = 0xaea2;
pub(super) const KVM_GET_TSC_KHZ: c_long = 0xaea3;
pub(super) const KVM_GET_XCRS: c_long = 0x8188_aea6;
pub(super) const KVM_SET_XCRS: c_long = 0x4188_aea7;
pub(super) const KVM_GET_XSAVE2: c_long = 0x9000_aecf;

pub(super) const KVM_CAP_EXT_CPUID: c_long = 7;
pub(super) const KVM_CAP_XSAVE: c_long = 55;
pub(super) const KVM_CAP_XCRS: c_long = 56;
pub(super) const KVM_CAP_TSC_DEADLINE_TIMER: c_long = 72;
pub(super) const KVM_CAP_SYNC_REGS: c_long = 74;
pub(super) const KVM_CAP_XSAVE2: c_long = 208;

pub(super) const KVM_VCPU_TSC_CTRL: u32 = 0;
pub(super) const KVM_VCPU_TSC_OFFSET: u64 = 0;

pub(super) const KVM_SYNC_X86_REGS: u64 = 1 << 0;
pub(super) const KVM_SYNC_X86_SREGS: u64 = 1 << 1;

// Exact byte offsets inside `struct kvm_run` on Linux x86-64.
pub(super) const KVM_RUN_OFF_IO_PORT: usize = 34;
pub(super) const KVM_RUN_OFF_VALID_REGS: usize = 288;
pub(super) const KVM_RUN_OFF_DIRTY_REGS: usize = 296;
pub(super) const KVM_RUN_OFF_SYNC_REGS: usize = 304;
pub(super) const KVM_RUN_OFF_SYNC_SREGS: usize = 448;
pub(super) const KVM_RUN_MIN_SYNC_MMAP_SIZE: usize =
    KVM_RUN_OFF_SYNC_SREGS + core::mem::size_of::<KvmSregs>();

/// Maximum standard-format XSAVE image size carried by `KVM_GET_XSAVE`/`KVM_SET_XSAVE` (`struct kvm_xsave`).
pub(super) const KVM_XSAVE_MAX_SIZE: usize = core::mem::size_of::<KvmXsave>();

// ---------------------------------------------------------------------------
// KVM UAPI structures
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct KvmRegs {
    pub(super) rax: u64,
    pub(super) rbx: u64,
    pub(super) rcx: u64,
    pub(super) rdx: u64,
    pub(super) rsi: u64,
    pub(super) rdi: u64,
    pub(super) rsp: u64,
    pub(super) rbp: u64,
    pub(super) r8: u64,
    pub(super) r9: u64,
    pub(super) r10: u64,
    pub(super) r11: u64,
    pub(super) r12: u64,
    pub(super) r13: u64,
    pub(super) r14: u64,
    pub(super) r15: u64,
    pub(super) rip: u64,
    pub(super) rflags: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct KvmSegment {
    pub(super) base: u64,
    pub(super) limit: u32,
    pub(super) selector: u16,
    pub(super) typ: u8,
    pub(super) present: u8,
    pub(super) dpl: u8,
    pub(super) db: u8,
    pub(super) s: u8,
    pub(super) l: u8,
    pub(super) g: u8,
    pub(super) avl: u8,
    pub(super) unusable: u8,
    pub(super) padding: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct KvmDtable {
    pub(super) base: u64,
    pub(super) limit: u16,
    pub(super) padding: [u16; 3],
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct KvmSregs {
    pub(super) cs: KvmSegment,
    pub(super) ds: KvmSegment,
    pub(super) es: KvmSegment,
    pub(super) fs: KvmSegment,
    pub(super) gs: KvmSegment,
    pub(super) ss: KvmSegment,
    pub(super) tr: KvmSegment,
    pub(super) ldt: KvmSegment,
    pub(super) gdt: KvmDtable,
    pub(super) idt: KvmDtable,
    pub(super) cr0: u64,
    pub(super) cr2: u64,
    pub(super) cr3: u64,
    pub(super) cr4: u64,
    pub(super) cr8: u64,
    pub(super) efer: u64,
    pub(super) apic_base: u64,
    pub(super) interrupt_bitmap: [u64; 4],
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmFpu {
    pub(super) fpr: [[u8; 16]; 8],
    pub(super) fcw: u16,
    pub(super) fsw: u16,
    pub(super) ftwx: u8,
    pub(super) pad1: u8,
    pub(super) last_opcode: u16,
    pub(super) last_ip: u64,
    pub(super) last_dp: u64,
    pub(super) xmm: [[u8; 16]; 16],
    pub(super) mxcsr: u32,
    pub(super) pad2: u32,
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
pub(super) struct KvmXsave {
    pub(super) region: [u32; 1024],
}

impl Default for KvmXsave {
    fn default() -> Self {
        Self { region: [0; 1024] }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmXcr {
    pub(super) xcr: u32,
    pub(super) reserved: u32,
    pub(super) value: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmXcrs {
    pub(super) nr_xcrs: u32,
    pub(super) flags: u32,
    pub(super) xcrs: [KvmXcr; 16],
    pub(super) padding: [u64; 16],
}

/// `struct kvm_vcpu_events`; only the exception fields are interpreted.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmVcpuEvents {
    pub(super) exception_injected: u8,
    pub(super) exception_nr: u8,
    pub(super) exception_has_error_code: u8,
    pub(super) exception_pending: u8,
    pub(super) exception_error_code: u32,
    pub(super) rest: [u64; 7],
}

const _: () = assert!(core::mem::size_of::<KvmVcpuEvents>() == 64);

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmMsrEntry {
    pub(super) index: u32,
    pub(super) reserved: u32,
    pub(super) data: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmMsrs<const N: usize> {
    pub(super) nmsrs: u32,
    pub(super) pad: u32,
    pub(super) entries: [KvmMsrEntry; N],
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct KvmCpuidEntry2 {
    pub(super) function: u32,
    pub(super) index: u32,
    pub(super) flags: u32,
    pub(super) eax: u32,
    pub(super) ebx: u32,
    pub(super) ecx: u32,
    pub(super) edx: u32,
    pub(super) padding: [u32; 3],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmPitConfig {
    pub(super) flags: u32,
    pub(super) pad: [u32; 15],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmClockData {
    pub(super) clock: u64,
    pub(super) flags: u32,
    pub(super) pad0: u32,
    pub(super) realtime: u64,
    pub(super) host_tsc: u64,
    pub(super) pad: [u32; 4],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmPitChannelState {
    pub(super) count: u32,
    pub(super) latched_count: u16,
    pub(super) count_latched: u8,
    pub(super) status_latched: u8,
    pub(super) status: u8,
    pub(super) read_state: u8,
    pub(super) write_state: u8,
    pub(super) write_latch: u8,
    pub(super) rw_mode: u8,
    pub(super) mode: u8,
    pub(super) bcd: u8,
    pub(super) gate: u8,
    pub(super) count_load_time: i64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmPitState2 {
    pub(super) channels: [KvmPitChannelState; 3],
    pub(super) flags: u32,
    pub(super) reserved: [u32; 9],
}

#[repr(C, align(8))]
#[derive(Copy, Clone)]
pub(super) struct KvmIrqchip {
    pub(super) chip_id: u32,
    pub(super) pad: u32,
    pub(super) chip: [u8; 512],
}

impl Default for KvmIrqchip {
    fn default() -> Self {
        Self {
            chip_id: 0,
            pad: 0,
            chip: [0; 512],
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmLapicState {
    pub(super) regs: [u8; 1024],
}

impl Default for KvmLapicState {
    fn default() -> Self {
        Self { regs: [0; 1024] }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmDebugregs {
    pub(super) db: [u64; 4],
    pub(super) dr6: u64,
    pub(super) dr7: u64,
    pub(super) flags: u64,
    pub(super) reserved: [u64; 9],
}

const _: () = {
    assert!(core::mem::size_of::<KvmRegs>() == 144);
    assert!(core::mem::size_of::<KvmSegment>() == 24);
    assert!(core::mem::size_of::<KvmDtable>() == 16);
    assert!(core::mem::size_of::<KvmSregs>() == 312);
    assert!(core::mem::size_of::<KvmFpu>() == 416);
    assert!(core::mem::size_of::<KvmXsave>() == 4096);
    assert!(core::mem::size_of::<KvmXcrs>() == 392);
    assert!(core::mem::size_of::<KvmMsrEntry>() == 16);
    assert!(core::mem::size_of::<KvmCpuidEntry2>() == 40);
    assert!(core::mem::size_of::<KvmPitConfig>() == 64);
    assert!(core::mem::size_of::<KvmClockData>() == 48);
    assert!(core::mem::size_of::<KvmPitChannelState>() == 24);
    assert!(core::mem::size_of::<KvmPitState2>() == 112);
    assert!(core::mem::size_of::<KvmIrqchip>() == 520);
    assert!(core::mem::align_of::<KvmIrqchip>() == 8);
    assert!(core::mem::size_of::<KvmLapicState>() == 1024);
    assert!(core::mem::size_of::<KvmDebugregs>() == 128);
};
