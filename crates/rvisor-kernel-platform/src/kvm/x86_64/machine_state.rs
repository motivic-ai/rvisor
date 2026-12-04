//! Linux x86-64 KVM [`Machine`] configuration encoding, state capture, and restore.

use core::ffi::c_long;
use core::mem::size_of;
use std::os::fd::RawFd;

use rvisor_kernel_core::PlatformError;

use super::super::machine::{Machine, MachineMismatch, MachineRestoreError, VcpuFd, VcpuGuard};
use super::super::sys::{
    E2BIG, EIO, KVM_GET_MP_STATE, KVM_SET_MP_STATE, KvmMpState, errno_to_platform_error, kvm_ioctl,
};
use super::super::vm::Vm;
use super::machine::{X86_64, X86_64VcpuConfig, X86_64VmConfig};
use super::uapi::{
    KVM_CAP_XSAVE2, KVM_GET_CLOCK, KVM_GET_DEBUGREGS, KVM_GET_IRQCHIP, KVM_GET_LAPIC,
    KVM_GET_MSR_INDEX_LIST, KVM_GET_MSRS, KVM_GET_PIT2, KVM_GET_REGS, KVM_GET_SREGS,
    KVM_GET_TSC_KHZ, KVM_GET_VCPU_EVENTS, KVM_GET_XCRS, KVM_GET_XSAVE, KVM_GET_XSAVE2,
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_SET_CLOCK,
    KVM_SET_DEBUGREGS, KVM_SET_IRQCHIP, KVM_SET_LAPIC, KVM_SET_MSRS, KVM_SET_PIT2, KVM_SET_REGS,
    KVM_SET_SREGS, KVM_SET_TSC_KHZ, KVM_SET_VCPU_EVENTS, KVM_SET_XCRS, KVM_SET_XSAVE,
    KVM_XSAVE_MAX_SIZE, KvmClockData, KvmDebugregs, KvmIrqchip, KvmLapicState, KvmPitState2,
    KvmRegs, KvmSregs, KvmVcpuEvents, KvmXcrs,
};

const CONFIG_MAGIC: &[u8; 8] = b"RVXC0001";
const STATE_MAGIC: &[u8; 8] = b"RVVX0002";
const MAX_VCPUS: usize = 255;

const IRQCHIP_IDS: [u32; 3] = [
    KVM_IRQCHIP_PIC_MASTER,
    KVM_IRQCHIP_PIC_SLAVE,
    KVM_IRQCHIP_IOAPIC,
];

const WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
const SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;

// MSR_KVM_ASYNC_PF_ACK (0x4b56_4d07) and IA32_UCODE_REV (0x8b) are omitted: neither holds guest state.
const LISTED_MSRS: &[u32] = &[
    0x0000_0010, // IA32_TSC
    0x0000_003a, // IA32_FEATURE_CONTROL
    0x0000_003b, // IA32_TSC_ADJUST
    0x0000_0048, // IA32_SPEC_CTRL
    0x0000_00e1, // IA32_UMWAIT_CONTROL
    0x0000_0122, // IA32_TSX_CTRL
    0x0000_0140, // MISC_FEATURES_ENABLES
    0x0000_0174, // IA32_SYSENTER_CS
    0x0000_0175, // IA32_SYSENTER_ESP
    0x0000_0176, // IA32_SYSENTER_EIP
    0x0000_017a, // IA32_MCG_STATUS
    0x0000_017b, // IA32_MCG_CTL
    0x0000_01a0, // IA32_MISC_ENABLE
    0x0000_01c4, // IA32_XFD
    0x0000_01c5, // IA32_XFD_ERR
    0x0000_01d9, // IA32_DEBUGCTL
    0x0000_0277, // IA32_PAT
    0x0000_06e0, // IA32_TSC_DEADLINE
    0x0000_0da0, // IA32_XSS
    0xc000_0081, // STAR
    0xc000_0082, // LSTAR
    0xc000_0083, // CSTAR
    0xc000_0084, // SFMASK
    0xc000_0102, // KERNEL_GS_BASE
    0xc000_0103, // TSC_AUX
    WALL_CLOCK_NEW,
    SYSTEM_TIME_NEW,
    0x4b56_4d06, // MSR_KVM_ASYNC_PF_INT
    0x4b56_4d02, // MSR_KVM_ASYNC_PF_EN
    0x4b56_4d03, // MSR_KVM_STEAL_TIME
    0x4b56_4d04, // MSR_KVM_PV_EOI_EN
    0x4b56_4d05, // MSR_KVM_POLL_CONTROL
];

// KVM in Linux 6.1 lets a guest write IA32_TSX_CTRL where the host has it and leaves it out of
// its index list, so it is saved wherever a vCPU holds it. Beside each index, a bit to try.
const UNLISTED_MSRS: &[(u32, u64)] = &[(0x0000_0122, 1)];

const ALWAYS_SAVED_MSRS: &[u32] = &[
    0x0000_02ff, // MTRRdefType
    0x0000_0200, // IA32_MTRR_PHYSBASE0
    0x0000_0201, // IA32_MTRR_PHYSMASK0
    0x0000_0202, // IA32_MTRR_PHYSBASE1
    0x0000_0203, // IA32_MTRR_PHYSMASK1
    0x0000_0204, // IA32_MTRR_PHYSBASE2
    0x0000_0205, // IA32_MTRR_PHYSMASK2
    0x0000_0206, // IA32_MTRR_PHYSBASE3
    0x0000_0207, // IA32_MTRR_PHYSMASK3
    0x0000_0208, // IA32_MTRR_PHYSBASE4
    0x0000_0209, // IA32_MTRR_PHYSMASK4
    0x0000_020a, // IA32_MTRR_PHYSBASE5
    0x0000_020b, // IA32_MTRR_PHYSMASK5
    0x0000_020c, // IA32_MTRR_PHYSBASE6
    0x0000_020d, // IA32_MTRR_PHYSMASK6
    0x0000_020e, // IA32_MTRR_PHYSBASE7
    0x0000_020f, // IA32_MTRR_PHYSMASK7
    0x0000_0250, // IA32_MTRR_FIX64K_00000
    0x0000_0258, // IA32_MTRR_FIX16K_80000
    0x0000_0259, // IA32_MTRR_FIX16K_A0000
    0x0000_0268, // IA32_MTRR_FIX4K_C0000
    0x0000_0269, // IA32_MTRR_FIX4K_C8000
    0x0000_026a, // IA32_MTRR_FIX4K_D0000
    0x0000_026b, // IA32_MTRR_FIX4K_D8000
    0x0000_026c, // IA32_MTRR_FIX4K_E0000
    0x0000_026d, // IA32_MTRR_FIX4K_E8000
    0x0000_026e, // IA32_MTRR_FIX4K_F0000
    0x0000_026f, // IA32_MTRR_FIX4K_F8000
];

/// Marker for `#[repr(C)]` KVM UAPI structs made solely of explicit integer
/// fields with no uninitialized padding bytes.
///
/// # Safety
///
/// Implementing types must be `#[repr(C)]`, contain zero compiler padding bytes,
/// and accept every bit pattern as a valid value.
unsafe trait UapiPod: Copy + Default {}

// SAFETY: `KvmClockData` is `#[repr(C)]` with fields `u64 + u32 + u32 + u64 + u64 + [u32; 4] = 48`
// bytes and zero compiler padding; every bit pattern is valid.
unsafe impl UapiPod for KvmClockData {}
// SAFETY: `KvmPitState2` is `#[repr(C)]` with `3 * KvmPitChannelState(u32 + u16 + 10*u8 + i64 = 24)
// + u32 + [u32; 9] = 112` bytes and zero compiler padding; every bit pattern is valid.
unsafe impl UapiPod for KvmPitState2 {}
// SAFETY: `KvmIrqchip` is `#[repr(C, align(8))]` with `u32 + u32 + [u8; 512] = 520` bytes and zero
// compiler padding; every bit pattern is valid.
unsafe impl UapiPod for KvmIrqchip {}
// SAFETY: `KvmMpState` is `#[repr(C)]` wrapping a single `u32` (4 bytes) with zero padding.
unsafe impl UapiPod for KvmMpState {}
// SAFETY: `KvmRegs` is `#[repr(C)]` with 18 `u64` fields (144 bytes) and zero padding.
unsafe impl UapiPod for KvmRegs {}
// SAFETY: `KvmSregs` is `#[repr(C)]` with `8 * KvmSegment(u64 + u32 + u16 + 10*u8 = 24)
// + 2 * KvmDtable(u64 + u16 + [u16; 3] = 16) + 7 * u64 + [u64; 4] = 312` bytes and zero padding.
unsafe impl UapiPod for KvmSregs {}
// SAFETY: `KvmXcrs` is `#[repr(C)]` with `u32 + u32 + 16 * KvmXcr(u32 + u32 + u64 = 16)
// + [u64; 16] = 392` bytes and zero padding.
unsafe impl UapiPod for KvmXcrs {}
// SAFETY: `KvmLapicState` is `#[repr(C)]` wrapping `[u8; 1024]` with zero padding.
unsafe impl UapiPod for KvmLapicState {}
// SAFETY: `KvmVcpuEvents` is `#[repr(C)]` with `4 * u8 + u32 + [u64; 7] = 64` bytes and zero
// compiler padding; every bit pattern is valid.
unsafe impl UapiPod for KvmVcpuEvents {}
// SAFETY: `KvmDebugregs` is `#[repr(C)]` with `[u64; 4] + 3 * u64 + [u64; 9] = 128` bytes and zero
// compiler padding; every bit pattern is valid.
unsafe impl UapiPod for KvmDebugregs {}

fn uapi_as_bytes<T: UapiPod>(val: &T) -> &[u8] {
    // SAFETY: `T: UapiPod` is a `#[repr(C)]` type with no uninitialized
    // padding bytes; `val` is valid for `size_of::<T>()` bytes and `u8` has
    // alignment 1.
    unsafe { core::slice::from_raw_parts((&raw const *val).cast::<u8>(), size_of::<T>()) }
}

fn uapi_from_bytes<T: UapiPod>(bytes: &[u8]) -> Result<T, PlatformError> {
    if bytes.len() != size_of::<T>() {
        return Err(PlatformError::InvalidArgument);
    }
    let mut out = T::default();
    // SAFETY: `T: UapiPod` is `Copy` with every bit pattern valid and no
    // padding invariants; `bytes.len() == size_of::<T>()` and `bytes` and `out`
    // do not overlap.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (&raw mut out).cast::<u8>(), size_of::<T>());
    }
    Ok(out)
}

/// The MSRs a save carries for the machine whose first vCPU is `vcpu_fd`, in a fixed order.
pub(super) fn query_save_msrs(kvm_fd: RawFd, vcpu_fd: RawFd) -> Result<Vec<u32>, PlatformError> {
    let mut hdr = [0u32; 1];
    let nmsrs = match kvm_ioctl(kvm_fd, KVM_GET_MSR_INDEX_LIST, hdr.as_mut_ptr() as c_long) {
        Ok(_) | Err(E2BIG) => hdr[0] as usize,
        Err(err) => return Err(errno_to_platform_error(err)),
    };
    let mut buf = vec![0u32; 1 + nmsrs];
    if nmsrs > 0 {
        buf[0] = u32::try_from(nmsrs).map_err(|_| PlatformError::Unsupported)?;
        kvm_ioctl(kvm_fd, KVM_GET_MSR_INDEX_LIST, buf.as_mut_ptr() as c_long)
            .map_err(errno_to_platform_error)?;
    }
    let actual = (buf[0] as usize).min(nmsrs);
    select_save_msrs(&buf[1..1 + actual], |msr, bit| {
        vcpu_holds_msr(vcpu_fd, msr, bit)
    })
}

fn select_save_msrs(
    listed: &[u32],
    vcpu_holds: impl Fn(u32, u64) -> Result<bool, PlatformError>,
) -> Result<Vec<u32>, PlatformError> {
    let mut msrs = Vec::with_capacity(LISTED_MSRS.len() + ALWAYS_SAVED_MSRS.len());
    for &msr in LISTED_MSRS {
        let unlisted = UNLISTED_MSRS.iter().find(|&&(index, _)| index == msr);
        if listed.contains(&msr) || matches!(unlisted, Some(&(_, bit)) if vcpu_holds(msr, bit)?) {
            msrs.push(msr);
        }
    }
    msrs.extend_from_slice(ALWAYS_SAVED_MSRS);
    Ok(msrs)
}

/// Whether the vCPU keeps a value written to `msr`. A read alone also succeeds where KVM answers
/// for registers it does not have (`ignore_msrs`), and such a write is dropped. A register that
/// answers the first read and not every call after it is an error: the vCPU may be left changed.
fn vcpu_holds_msr(vcpu_fd: RawFd, msr: u32, bit: u64) -> Result<bool, PlatformError> {
    let get = || {
        let mut one = [1u64, u64::from(msr), 0];
        kvm_ioctl(vcpu_fd, KVM_GET_MSRS, one.as_mut_ptr() as c_long)
            .map(|count| (count == 1).then_some(one[2]))
            .map_err(errno_to_platform_error)
    };
    let set = |value: u64| {
        let one = [1u64, u64::from(msr), value];
        kvm_ioctl(vcpu_fd, KVM_SET_MSRS, one.as_ptr() as c_long)
            .map(|count| count == 1)
            .map_err(errno_to_platform_error)
    };
    keeps_a_written_bit(get, set, bit)
}

/// `get` is `None` and `set` is `false` where KVM completed no entry.
fn keeps_a_written_bit(
    get: impl Fn() -> Result<Option<u64>, PlatformError>,
    set: impl Fn(u64) -> Result<bool, PlatformError>,
    bit: u64,
) -> Result<bool, PlatformError> {
    let Some(value) = get()? else {
        return Ok(false);
    };
    let written = set(value ^ bit)?;
    let read = get()?;
    let put_back = set(value)?;
    match read {
        Some(read) if written && put_back => Ok(read == value ^ bit),
        _ => Err(PlatformError::Backend(EIO)),
    }
}

pub(super) fn vm_xsave_size(vm: &Vm) -> Result<(usize, bool), PlatformError> {
    let cap = vm.check_extension(KVM_CAP_XSAVE2);
    if cap > 0 {
        let size = usize::try_from(cap).map_err(|_| PlatformError::Unsupported)?;
        if size < KVM_XSAVE_MAX_SIZE || !size.is_multiple_of(4) {
            return Err(PlatformError::Unsupported);
        }
        Ok((size, true))
    } else {
        Ok((KVM_XSAVE_MAX_SIZE, false))
    }
}

pub(super) fn encode_config(_vm: &X86_64VmConfig, vcpus: &[X86_64VcpuConfig], out: &mut Vec<u8>) {
    out.extend_from_slice(CONFIG_MAGIC);
    let count = u32::try_from(vcpus.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&count.to_le_bytes());
}

pub(super) fn decode_config(
    bytes: &[u8],
) -> Result<(X86_64VmConfig, Vec<X86_64VcpuConfig>), PlatformError> {
    if bytes.len() != 12 || &bytes[0..8] != CONFIG_MAGIC {
        return Err(PlatformError::InvalidArgument);
    }
    let count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if count == 0 || count > MAX_VCPUS {
        return Err(PlatformError::InvalidArgument);
    }
    Ok((X86_64VmConfig, vec![X86_64VcpuConfig; count]))
}

pub(super) fn flush_to_guest_ram(m: &Machine<X86_64>) -> Result<(), PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    Ok(())
}

fn push_section(out: &mut Vec<u8>, data: &[u8]) -> Result<(), PlatformError> {
    let len = u32::try_from(data.len()).map_err(|_| PlatformError::InvalidArgument)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
}

fn push_uapi_section<T: UapiPod>(out: &mut Vec<u8>, val: &T) -> Result<(), PlatformError> {
    push_section(out, uapi_as_bytes(val))
}

pub(super) fn save(m: &Machine<X86_64>, out: &mut Vec<u8>) -> Result<(), PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    for (vcpu, guard) in m.vcpus.iter().zip(&guards) {
        if vcpu.has_run() && !guard.is_settled() {
            return Err(PlatformError::InvalidArgument);
        }
    }
    if m.vcpus.len() != m.config.1.len() {
        return Err(PlatformError::InvalidArgument);
    }

    let start_len = out.len();
    let res = save_locked(m, &guards, out);
    if res.is_err() {
        out.truncate(start_len);
    }
    res
}

fn save_locked(
    m: &Machine<X86_64>,
    guards: &[VcpuGuard<'_>],
    out: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let vm_fd = m.vm.as_raw_fd();

    let mut clock = KvmClockData::default();
    kvm_ioctl(vm_fd, KVM_GET_CLOCK, (&raw mut clock) as c_long).map_err(errno_to_platform_error)?;

    let mut pit2 = KvmPitState2::default();
    kvm_ioctl(vm_fd, KVM_GET_PIT2, (&raw mut pit2) as c_long).map_err(errno_to_platform_error)?;

    let mut irqchips = [KvmIrqchip::default(); 3];
    for (chip, id) in irqchips.iter_mut().zip(IRQCHIP_IDS) {
        chip.chip_id = id;
        kvm_ioctl(vm_fd, KVM_GET_IRQCHIP, (&raw mut *chip) as c_long)
            .map_err(errno_to_platform_error)?;
    }

    let (xsave_size, has_xsave2) = vm_xsave_size(&m.vm)?;
    let xsave_ioctl = if has_xsave2 {
        KVM_GET_XSAVE2
    } else {
        KVM_GET_XSAVE
    };

    out.extend_from_slice(STATE_MAGIC);

    let mut cfg_bytes = Vec::with_capacity(12);
    encode_config(&m.config.0, &m.config.1, &mut cfg_bytes);
    push_section(out, &cfg_bytes)?;

    push_uapi_section(out, &clock)?;
    push_uapi_section(out, &pit2)?;
    for chip in &irqchips {
        push_uapi_section(out, chip)?;
    }

    let msr_indices = &m.irqchip.save_msrs;
    for guard in guards {
        let vcpu_fd = guard.as_raw_fd();

        let mut mp_state = KvmMpState::default();
        kvm_ioctl(vcpu_fd, KVM_GET_MP_STATE, (&raw mut mp_state) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut regs = KvmRegs::default();
        kvm_ioctl(vcpu_fd, KVM_GET_REGS, (&raw mut regs) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut sregs = KvmSregs::default();
        kvm_ioctl(vcpu_fd, KVM_GET_SREGS, (&raw mut sregs) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut xcrs = KvmXcrs::default();
        kvm_ioctl(vcpu_fd, KVM_GET_XCRS, (&raw mut xcrs) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut xsave_words = vec![0u32; xsave_size / 4];
        kvm_ioctl(vcpu_fd, xsave_ioctl, xsave_words.as_mut_ptr() as c_long)
            .map_err(errno_to_platform_error)?;

        let mut lapic = KvmLapicState::default();
        kvm_ioctl(vcpu_fd, KVM_GET_LAPIC, (&raw mut lapic) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut events = KvmVcpuEvents::default();
        kvm_ioctl(vcpu_fd, KVM_GET_VCPU_EVENTS, (&raw mut events) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut debugregs = KvmDebugregs::default();
        kvm_ioctl(vcpu_fd, KVM_GET_DEBUGREGS, (&raw mut debugregs) as c_long)
            .map_err(errno_to_platform_error)?;

        let mut msr_pairs = Vec::with_capacity(msr_indices.len());
        if !msr_indices.is_empty() {
            let mut buf = vec![0u64; 1 + msr_indices.len() * 2];
            buf[0] = msr_indices.len() as u64;
            for (i, &idx) in msr_indices.iter().enumerate() {
                buf[1 + i * 2] = idx as u64;
            }
            let got = kvm_ioctl(vcpu_fd, KVM_GET_MSRS, buf.as_mut_ptr() as c_long)
                .map_err(errno_to_platform_error)?;
            if usize::try_from(got).ok() != Some(msr_indices.len()) {
                return Err(PlatformError::Backend(EIO));
            }
            for (i, &idx) in msr_indices.iter().enumerate() {
                msr_pairs.push((idx, buf[1 + i * 2 + 1]));
            }
        }

        push_uapi_section(out, &mp_state)?;
        push_uapi_section(out, &regs)?;
        push_uapi_section(out, &sregs)?;
        push_uapi_section(out, &xcrs)?;

        let xsave_len = u32::try_from(xsave_size).map_err(|_| PlatformError::InvalidArgument)?;
        out.extend_from_slice(&xsave_len.to_le_bytes());
        for word in &xsave_words {
            out.extend_from_slice(&word.to_le_bytes());
        }

        push_uapi_section(out, &lapic)?;
        push_uapi_section(out, &events)?;
        push_uapi_section(out, &debugregs)?;

        let msr_sec_len = 4usize
            .checked_add(
                msr_pairs
                    .len()
                    .checked_mul(12)
                    .ok_or(PlatformError::InvalidArgument)?,
            )
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(PlatformError::InvalidArgument)?;
        out.extend_from_slice(&msr_sec_len.to_le_bytes());
        let msr_count =
            u32::try_from(msr_pairs.len()).map_err(|_| PlatformError::InvalidArgument)?;
        out.extend_from_slice(&msr_count.to_le_bytes());
        for (idx, val) in msr_pairs {
            out.extend_from_slice(&idx.to_le_bytes());
            out.extend_from_slice(&val.to_le_bytes());
        }
    }

    let bsp = guards.first().ok_or(PlatformError::InvalidArgument)?;
    push_section(out, &tsc_khz(bsp.as_raw_fd())?.to_le_bytes())
}

fn tsc_khz(fd: RawFd) -> Result<u32, PlatformError> {
    let khz = kvm_ioctl(fd, KVM_GET_TSC_KHZ, 0).map_err(errno_to_platform_error)?;
    valid_tsc_khz(u32::try_from(khz).map_err(|_| PlatformError::InvalidArgument)?)
}

fn valid_tsc_khz(khz: u32) -> Result<u32, PlatformError> {
    if khz == 0 || khz > i32::MAX as u32 {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(khz)
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], PlatformError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.buf.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u32(&mut self) -> Result<u32, PlatformError> {
        let b = self.read_exact(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, PlatformError> {
        let b = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_section(&mut self) -> Result<&'a [u8], PlatformError> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| PlatformError::InvalidArgument)?;
        self.read_exact(len)
    }

    fn read_uapi<T: UapiPod>(&mut self) -> Result<T, PlatformError> {
        let sec = self.read_section()?;
        uapi_from_bytes(sec)
    }

    fn finish(self) -> Result<(), PlatformError> {
        if self.pos != self.buf.len() {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(())
    }
}

struct DecodedVcpuState {
    mp_state: KvmMpState,
    regs: KvmRegs,
    sregs: KvmSregs,
    xcrs: KvmXcrs,
    xsave: Vec<u32>,
    lapic: KvmLapicState,
    events: KvmVcpuEvents,
    debugregs: KvmDebugregs,
    msrs: Vec<(u32, u64)>,
}

struct DecodedState {
    tsc_khz: u32,
    clock: KvmClockData,
    pit2: KvmPitState2,
    irqchips: [KvmIrqchip; 3],
    vcpus: Vec<DecodedVcpuState>,
}

fn decode_state(
    state: &[u8],
    expected_config: &(X86_64VmConfig, Vec<X86_64VcpuConfig>),
    expected_xsave_size: usize,
    expected_msrs: &[u32],
) -> Result<DecodedState, PlatformError> {
    let mut r = Reader::new(state);
    if r.read_exact(8)? != STATE_MAGIC {
        return Err(PlatformError::InvalidArgument);
    }

    let cfg_sec = r.read_section()?;
    let cfg = decode_config(cfg_sec)?;
    if cfg != *expected_config {
        return Err(PlatformError::InvalidArgument);
    }

    let clock = r.read_uapi::<KvmClockData>()?;
    let pit2 = r.read_uapi::<KvmPitState2>()?;
    let mut irqchips = [KvmIrqchip::default(); 3];
    for (slot, expected_id) in irqchips.iter_mut().zip(IRQCHIP_IDS) {
        let chip = r.read_uapi::<KvmIrqchip>()?;
        if chip.chip_id != expected_id {
            return Err(PlatformError::InvalidArgument);
        }
        *slot = chip;
    }

    let vcpu_count = cfg.1.len();
    let mut vcpus = Vec::with_capacity(vcpu_count);
    for _ in 0..vcpu_count {
        let mp_state = r.read_uapi::<KvmMpState>()?;
        let regs = r.read_uapi::<KvmRegs>()?;
        let sregs = r.read_uapi::<KvmSregs>()?;
        let xcrs = r.read_uapi::<KvmXcrs>()?;

        let xsave_sec = r.read_section()?;
        if xsave_sec.len() != expected_xsave_size {
            return Err(PlatformError::InvalidArgument);
        }
        let mut xsave = Vec::with_capacity(expected_xsave_size / 4);
        for chunk in xsave_sec.as_chunks::<4>().0 {
            xsave.push(u32::from_le_bytes(*chunk));
        }

        let lapic = r.read_uapi::<KvmLapicState>()?;
        let events = r.read_uapi::<KvmVcpuEvents>()?;
        let debugregs = r.read_uapi::<KvmDebugregs>()?;

        let msr_sec = r.read_section()?;
        let mut mr = Reader::new(msr_sec);
        let count = usize::try_from(mr.read_u32()?).map_err(|_| PlatformError::InvalidArgument)?;
        if count != expected_msrs.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let mut msrs = Vec::with_capacity(count);
        for &idx in expected_msrs {
            if mr.read_u32()? != idx {
                return Err(PlatformError::InvalidArgument);
            }
            let val = mr.read_u64()?;
            msrs.push((idx, val));
        }
        mr.finish()?;

        vcpus.push(DecodedVcpuState {
            mp_state,
            regs,
            sregs,
            xcrs,
            xsave,
            lapic,
            events,
            debugregs,
            msrs,
        });
    }

    let tsc_khz = u32::from_le_bytes(
        r.read_section()?
            .try_into()
            .map_err(|_| PlatformError::InvalidArgument)?,
    );
    valid_tsc_khz(tsc_khz)?;
    r.finish()?;
    Ok(DecodedState {
        tsc_khz,
        clock,
        pit2,
        irqchips,
        vcpus,
    })
}

impl X86_64 {
    /// Guest physical byte ranges KVM may access while this saved ISA state is set, including
    /// addresses outside the machine's memory slots. The system-time setter read at Linux 6.1
    /// and 7.0 maps its page at once; the one at 5.15 only records the address until the vCPU
    /// runs, so there that setter does not access the range listed for it.
    pub fn restore_guest_ranges(
        config: &(X86_64VmConfig, Vec<X86_64VcpuConfig>),
        view: &[u8],
        state: &[u8],
    ) -> Result<Vec<(u64, u64)>, PlatformError> {
        use super::machine::{CR0_PG, CR4_PAE, EFER_LMA};
        use rvisor_kernel_arch::x86_64::PAGE_SIZE;

        let view = super::machine_view::decode(view)?;
        let size = view.xsave_size as usize;
        if size < KVM_XSAVE_MAX_SIZE || !size.is_multiple_of(4) {
            return Err(PlatformError::InvalidArgument);
        }
        let msrs: Vec<_> = view.msrs.iter().copied().map(u32::from_le_bytes).collect();
        let decoded = decode_state(state, config, size, &msrs)?;
        let mut ranges = Vec::new();
        for vcpu in decoded.vcpus {
            // KVM_SET_SREGS loads four 8-byte PDPTEs for legacy PAE paging.
            let s = vcpu.sregs;
            if s.cr0 & CR0_PG != 0 && s.cr4 & CR4_PAE != 0 && s.efer & EFER_LMA == 0 {
                ranges.push((s.cr3 & !31, 32));
            }
            for (index, value) in vcpu.msrs {
                match index {
                    // kvm_write_wall_clock reads the version and writes pvclock_wall_clock.
                    WALL_CLOCK_NEW if value != 0 => ranges.push((value, 12)),
                    SYSTEM_TIME_NEW if value & 1 != 0 => {
                        // kvm_gpc_activate (Linux 6.1, 7.0) maps the page now, if the
                        // 32-byte pvclock_vcpu_time_info fits on it.
                        let addr = value & !1;
                        if addr % PAGE_SIZE <= PAGE_SIZE - 32 {
                            ranges.push((addr, 32));
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(ranges)
    }
}

fn lock_for_restore(m: &Machine<X86_64>) -> Result<Vec<VcpuGuard<'_>>, PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    if m.vcpus.iter().any(VcpuFd::has_run) || m.vcpus.len() != m.config.1.len() {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(guards)
}

fn set_tsc_khz(fd: RawFd, saved: u32) -> Result<(), MachineRestoreError> {
    let host = tsc_khz(fd);
    kvm_ioctl(fd, KVM_SET_TSC_KHZ, saved.into()).map_err(|_| {
        MachineRestoreError::Mismatch(MachineMismatch::TscFrequency { saved, host })
    })?;
    Ok(())
}

pub(super) fn prepare_restore(
    m: &Machine<X86_64>,
    state: &[u8],
) -> Result<(), MachineRestoreError> {
    let guards = lock_for_restore(m)?;
    let decoded = decode_state(state, &m.config, m.irqchip.xsave_size, &m.irqchip.save_msrs)?;
    for guard in &guards {
        set_tsc_khz(guard.as_raw_fd(), decoded.tsc_khz)?;
    }
    Ok(())
}

pub(super) fn restore(m: &Machine<X86_64>, state: &[u8]) -> Result<(), PlatformError> {
    let guards = lock_for_restore(m)?;
    let decoded = decode_state(state, &m.config, m.irqchip.xsave_size, &m.irqchip.save_msrs)?;
    let vm_fd = m.vm.as_raw_fd();
    for chip in &decoded.irqchips {
        kvm_ioctl(vm_fd, KVM_SET_IRQCHIP, (&raw const *chip) as c_long)
            .map_err(errno_to_platform_error)?;
    }

    kvm_ioctl(vm_fd, KVM_SET_PIT2, (&raw const decoded.pit2) as c_long)
        .map_err(errno_to_platform_error)?;

    let clock_to_set = KvmClockData {
        clock: decoded.clock.clock,
        ..KvmClockData::default()
    };
    kvm_ioctl(vm_fd, KVM_SET_CLOCK, (&raw const clock_to_set) as c_long)
        .map_err(errno_to_platform_error)?;

    for (guard, vcpu_state) in guards.iter().zip(&decoded.vcpus) {
        let vcpu_fd = guard.as_raw_fd();

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_SREGS,
            (&raw const vcpu_state.sregs) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_XCRS,
            (&raw const vcpu_state.xcrs) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(vcpu_fd, KVM_SET_XSAVE, vcpu_state.xsave.as_ptr() as c_long)
            .map_err(errno_to_platform_error)?;

        // Before the MSRs: KVM drops IA32_TSC_DEADLINE unless the LAPIC timer
        // is already in TSC-deadline mode.
        kvm_ioctl(
            vcpu_fd,
            KVM_SET_LAPIC,
            (&raw const vcpu_state.lapic) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        if !vcpu_state.msrs.is_empty() {
            let count = vcpu_state.msrs.len();
            let mut buf = vec![0u64; 1 + count * 2];
            buf[0] = u32::try_from(count).map_err(|_| PlatformError::InvalidArgument)? as u64;
            for (i, &(idx, val)) in vcpu_state.msrs.iter().enumerate() {
                buf[1 + i * 2] = idx as u64;
                buf[1 + i * 2 + 1] = val;
            }
            let written = kvm_ioctl(vcpu_fd, KVM_SET_MSRS, buf.as_ptr() as c_long)
                .map_err(errno_to_platform_error)?;
            if usize::try_from(written).ok() != Some(count) {
                return Err(PlatformError::Backend(EIO));
            }
        }

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_REGS,
            (&raw const vcpu_state.regs) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_VCPU_EVENTS,
            (&raw const vcpu_state.events) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_DEBUGREGS,
            (&raw const vcpu_state.debugregs) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(
            vcpu_fd,
            KVM_SET_MP_STATE,
            (&raw const vcpu_state.mp_state) as c_long,
        )
        .map_err(errno_to_platform_error)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Kvm, MachineArch};

    #[test]
    fn an_msr_kvm_does_not_list_is_saved_where_a_vcpu_holds_it() {
        const TSX_CTRL: u32 = 0x122;
        let listed = [0x10, 0xe1, TSX_CTRL, 0x140];
        let unlisted = [0x10, 0xe1, 0x140];
        let with = select_save_msrs(&listed, |_, _| Ok(false)).unwrap();
        assert_eq!(with[..4], listed);
        assert_eq!(with[4..], *ALWAYS_SAVED_MSRS);
        let held = |msr, bit| Ok(msr == TSX_CTRL && bit == 1);
        assert_eq!(select_save_msrs(&unlisted, held).unwrap(), with);
        let without = select_save_msrs(&unlisted, |_, _| Ok(false)).unwrap();
        assert_eq!(without[..3], unlisted);
        // Only the MSRs named as possibly unlisted are tried, and a failed try fails the build.
        let all = select_save_msrs(&[], |_, _| Ok(true)).unwrap();
        assert_eq!(all[0], TSX_CTRL);
        assert_eq!(all[1..], *ALWAYS_SAVED_MSRS);
        assert_eq!(
            select_save_msrs(&unlisted, |_, _| Err(PlatformError::OutOfMemory)),
            Err(PlatformError::OutOfMemory)
        );
    }

    #[test]
    fn a_vcpu_holds_an_msr_it_keeps_and_not_one_it_lacks() {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping MSR test: /dev/kvm unavailable");
                return;
            }
            Err(e) => panic!("open KVM: {e}"),
        };
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).unwrap();
        let vcpu = machine.vcpus[0].lock().unwrap();
        let fd = vcpu.as_raw_fd();
        const SYSENTER_CS: u32 = 0x174;
        let read = || {
            let mut one = [1u64, u64::from(SYSENTER_CS), 0];
            kvm_ioctl(fd, KVM_GET_MSRS, one.as_mut_ptr() as c_long).unwrap();
            one[2]
        };
        let before = read();
        assert_eq!(vcpu_holds_msr(fd, SYSENTER_CS, 8), Ok(true));
        assert_eq!(read(), before);
        // No register is defined at this index.
        assert_eq!(vcpu_holds_msr(fd, 0x9999_9999, 1), Ok(false));
        // KVM reads IA32_EFER and completes no entry for a write with a reserved bit set.
        let short = Err(PlatformError::Backend(EIO));
        assert_eq!(vcpu_holds_msr(fd, 0xC000_0080, 2), short);
    }

    #[test]
    fn a_register_that_drops_its_writes_is_not_held() {
        use std::cell::Cell;
        let kept = Cell::new(2u64);
        let read = || Ok(Some(kept.get()));
        let keep = |value| {
            kept.set(value);
            Ok(true)
        };
        assert_eq!(keeps_a_written_bit(read, keep, 1), Ok(true));
        assert_eq!(kept.get(), 2);
        assert_eq!(keeps_a_written_bit(read, |_| Ok(true), 1), Ok(false));
        assert_eq!(keeps_a_written_bit(|| Ok(None), keep, 1), Ok(false));
        let oom = PlatformError::OutOfMemory;
        assert_eq!(keeps_a_written_bit(|| Err(oom), keep, 1), Err(oom));
        assert_eq!(keeps_a_written_bit(read, |_| Err(oom), 1), Err(oom));
        assert_eq!(kept.get(), 2);
    }

    #[test]
    fn a_register_that_stops_answering_fails_discovery() {
        use std::cell::Cell;
        let short = Err(PlatformError::Backend(EIO));
        for skipped in 1..=3 {
            let kept = Cell::new(2u64);
            let calls = Cell::new(0);
            let answers = || calls.replace(calls.get() + 1) != skipped;
            let read = || Ok(answers().then(|| kept.get()));
            let keep = |value| {
                let done = answers();
                if done {
                    kept.set(value);
                }
                Ok(done)
            };
            assert_eq!(keeps_a_written_bit(read, keep, 1), short, "call {skipped}");
            assert_eq!(calls.get(), 4, "call {skipped}");
            assert_eq!(
                kept.get(),
                if skipped == 3 { 3 } else { 2 },
                "call {skipped}"
            );
        }
    }

    #[test]
    fn machine_view_is_the_same_for_any_number_of_vcpus() {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping machine view test: /dev/kvm unavailable");
                return;
            }
            Err(e) => panic!("open KVM: {e}"),
        };
        let one = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).unwrap();
        let three = X86_64::build(
            &kvm,
            &X86_64VmConfig,
            &[X86_64VcpuConfig, X86_64VcpuConfig, X86_64VcpuConfig],
        )
        .unwrap();
        assert!(!X86_64::machine_view(&one).is_empty());
        assert_eq!(X86_64::machine_view(&one), X86_64::machine_view(&three));
    }

    #[test]
    fn decoder_refuses_unreadable_tsc_frequencies() {
        let config = (X86_64VmConfig, vec![X86_64VcpuConfig]);
        let mut bytes = STATE_MAGIC.to_vec();
        let mut cfg = Vec::new();
        encode_config(&config.0, &config.1, &mut cfg);
        push_section(&mut bytes, &cfg).unwrap();
        push_uapi_section(&mut bytes, &KvmClockData::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmPitState2::default()).unwrap();
        for chip_id in IRQCHIP_IDS {
            push_uapi_section(
                &mut bytes,
                &KvmIrqchip {
                    chip_id,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        push_uapi_section(&mut bytes, &KvmMpState::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmRegs::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmSregs::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmXcrs::default()).unwrap();
        push_section(&mut bytes, &[0; KVM_XSAVE_MAX_SIZE]).unwrap();
        push_uapi_section(&mut bytes, &KvmLapicState::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmVcpuEvents::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmDebugregs::default()).unwrap();
        push_section(&mut bytes, &0u32.to_le_bytes()).unwrap();
        push_section(&mut bytes, &1u32.to_le_bytes()).unwrap();

        let end = bytes.len();
        for (rate, expected) in [
            (1, Ok(1)),
            (0, Err(PlatformError::InvalidArgument)),
            (i32::MAX as u32, Ok(i32::MAX as u32)),
            (i32::MAX as u32 + 1, Err(PlatformError::InvalidArgument)),
        ] {
            bytes[end - 4..].copy_from_slice(&rate.to_le_bytes());
            assert_eq!(
                decode_state(&bytes, &config, KVM_XSAVE_MAX_SIZE, &[]).map(|s| s.tsc_khz),
                expected
            );
        }
    }

    fn kvm_with_tsc_control() -> Option<Kvm> {
        const KVM_CAP_TSC_CONTROL: c_long = 60;
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping TSC scaling test: /dev/kvm unavailable");
                return None;
            }
            Err(e) => panic!("open KVM: {e}"),
        };
        if kvm.check_extension(KVM_CAP_TSC_CONTROL) <= 0 {
            eprintln!("skipping TSC scaling test: KVM_CAP_TSC_CONTROL unavailable");
            return None;
        }
        Some(kvm)
    }

    #[test]
    fn refused_tsc_frequency_reports_the_host_frequency() {
        let Some(kvm) = kvm_with_tsc_control() else {
            return;
        };
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).unwrap();
        let vcpu = machine.vcpus[0].lock().unwrap();
        let fd = vcpu.as_raw_fd();
        let host = tsc_khz(fd).unwrap();
        assert_eq!(
            set_tsc_khz(fd, u32::MAX),
            Err(MachineRestoreError::Mismatch(
                MachineMismatch::TscFrequency {
                    saved: u32::MAX,
                    host: Ok(host)
                }
            ))
        );
    }

    #[test]
    fn restore_scales_every_vcpu_to_the_saved_frequency() {
        let Some(kvm) = kvm_with_tsc_control() else {
            return;
        };
        let build =
            || X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig]).unwrap();
        let src = build();
        let scaled = tsc_khz(src.vcpus[0].lock().unwrap().as_raw_fd()).unwrap() / 2;
        for vcpu in &src.vcpus {
            kvm_ioctl(
                vcpu.lock().unwrap().as_raw_fd(),
                KVM_SET_TSC_KHZ,
                scaled.into(),
            )
            .unwrap();
        }
        let mut state = Vec::new();
        save(&src, &mut state).unwrap();
        let dest = build();
        X86_64::prepare_restore(&dest, X86_64::machine_view(&src), &state).unwrap();
        X86_64::restore_state(&dest, &state).unwrap();
        let mut restored = Vec::new();
        save(&dest, &mut restored).unwrap();
        let tsc_values = |bytes: &[u8]| {
            decode_state(
                bytes,
                &src.config,
                src.irqchip.xsave_size,
                &src.irqchip.save_msrs,
            )
            .unwrap()
            .vcpus
            .into_iter()
            .map(|v| v.msrs.into_iter().find(|&(idx, _)| idx == 0x10).unwrap().1)
            .collect::<Vec<_>>()
        };
        for (i, (before, after)) in tsc_values(&state)
            .into_iter()
            .zip(tsc_values(&restored))
            .enumerate()
        {
            let delta = before.abs_diff(after);
            assert!(
                delta < 5_000 * u64::from(scaled),
                "vCPU {i}: TSC moved by {delta} ticks at {scaled} kHz"
            );
        }
        for vcpu in &dest.vcpus {
            assert_eq!(tsc_khz(vcpu.lock().unwrap().as_raw_fd()).unwrap(), scaled);
        }
    }

    #[test]
    fn mce_control_msrs_are_selected_when_kvm_lists_them() {
        const MCG_STATUS: u32 = 0x0000_017a;
        const MCG_CTL: u32 = 0x0000_017b;
        let listed = [0x10, 0x176, MCG_STATUS, MCG_CTL, 0x1a0];
        let selected = select_save_msrs(&listed, |_, _| Ok(false)).unwrap();
        assert_eq!(selected[..5], listed);
        assert_eq!(selected[5..], *ALWAYS_SAVED_MSRS);

        let without_mce = select_save_msrs(&[0x10, 0x176, 0x1a0], |_, _| Ok(false)).unwrap();
        assert!(!without_mce.contains(&MCG_STATUS));
        assert!(!without_mce.contains(&MCG_CTL));
    }

    #[test]
    fn restore_preserves_listed_mce_control_msrs() {
        const MCG_STATUS: u32 = 0x0000_017a;
        const MCG_CTL: u32 = 0x0000_017b;
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping MCE MSR test: /dev/kvm unavailable");
                return;
            }
            Err(e) => panic!("open KVM: {e}"),
        };
        let src = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).unwrap();
        if !src.irqchip.save_msrs.contains(&MCG_STATUS) {
            eprintln!("skipping MCE MSR test: KVM does not list IA32_MCG_STATUS");
            return;
        }
        assert!(
            src.irqchip.save_msrs.contains(&MCG_CTL),
            "KVM listed IA32_MCG_STATUS without IA32_MCG_CTL"
        );

        let read_msr = |fd: RawFd, index: u32| -> u64 {
            let mut one = [1u64, u64::from(index), 0];
            let count = kvm_ioctl(fd, KVM_GET_MSRS, one.as_mut_ptr() as c_long).unwrap();
            assert_eq!(count, 1);
            one[2]
        };
        let write_msr = |fd: RawFd, index: u32, val: u64| {
            let one = [1u64, u64::from(index), val];
            let count = kvm_ioctl(fd, KVM_SET_MSRS, one.as_ptr() as c_long).unwrap();
            assert_eq!(count, 1);
        };

        // Write a non-zero IA32_MCG_STATUS (RIPV | MCIP = 0x5) on src, save, and restore to dest.
        let expected_status = 0x5u64;
        let expected_ctl = {
            let vcpu = src.vcpus[0].lock().unwrap();
            write_msr(vcpu.as_raw_fd(), MCG_STATUS, expected_status);
            assert_eq!(read_msr(vcpu.as_raw_fd(), MCG_STATUS), expected_status);
            read_msr(vcpu.as_raw_fd(), MCG_CTL)
        };

        let mut state = Vec::new();
        save(&src, &mut state).unwrap();

        let dest = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).unwrap();
        X86_64::prepare_restore(&dest, X86_64::machine_view(&src), &state).unwrap();
        X86_64::restore_state(&dest, &state).unwrap();

        let dest_vcpu = dest.vcpus[0].lock().unwrap();
        assert_eq!(read_msr(dest_vcpu.as_raw_fd(), MCG_STATUS), expected_status);
        assert_eq!(read_msr(dest_vcpu.as_raw_fd(), MCG_CTL), expected_ctl);
    }
}
