//! Linux x86-64 [`MachineArch`] implementation for full-VM KVM guests.

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, Ordering};
use std::os::fd::AsRawFd;

use rvisor_kernel_arch::x86_64::PAGE_SIZE;
use rvisor_kernel_core::PlatformError;

use super::super::dirty_ring::VcpuDirtyRing;
use super::super::machine::{Machine, MachineArch, MachineRestoreError, VcpuFd, VcpuGuard};
use super::super::sys::{KVM_CAP_IMMEDIATE_EXIT, errno_to_platform_error, kvm_ioctl};
use super::super::vm::{Kvm, RunPage};
use super::cpuid::{query_supported_cpuid, set_vcpu_cpuid};
use super::machine_state::{
    decode_config, encode_config, flush_to_guest_ram, query_save_msrs, restore, save, vm_xsave_size,
};
use super::uapi::{
    KVM_CAP_TSC_DEADLINE_TIMER, KVM_CREATE_IRQCHIP, KVM_CREATE_PIT2, KVM_GET_SREGS,
    KVM_PIT_SPEAKER_DUMMY, KVM_SET_IDENTITY_MAP_ADDR, KVM_SET_REGS, KVM_SET_SREGS,
    KVM_SET_TSS_ADDR, KvmCpuidEntry2, KvmDtable, KvmPitConfig, KvmRegs, KvmSegment, KvmSregs,
};

const CPUID_1_ECX_PDCM: u32 = 1 << 15;
const CPUID_1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const CPUID_1_ECX_HYPERVISOR: u32 = 1 << 31;
/// AMD extended performance-monitoring feature bits in `CPUID.80000001H:ECX`:
/// `PerfCtrExtCore` (23), `PerfCtrExtNB` (24), and `PerfCtrExtL2I` (28).
const CPUID_EXT1_ECX_PMU_MASK: u32 = (1 << 23) | (1 << 24) | (1 << 28);
const TSS_ADDR: u64 = 0xfffb_d000;
const IDENTITY_MAP_ADDR: u64 = 0xfffb_c000;

const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_AM: u64 = 1 << 18;
pub(super) const CR0_PG: u64 = 1 << 31;
pub(super) const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
pub(super) const EFER_LMA: u64 = 1 << 10;

const LONG_MODE_CS_SELECTOR: u16 = 0x10;
const LONG_MODE_DATA_SELECTOR: u16 = 0x18;

/// Linux x86-64 KVM machine architecture marker.
pub struct X86_64;

/// VM-wide configuration for an x86-64 KVM machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct X86_64VmConfig;

/// Per-vCPU configuration for an x86-64 KVM machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct X86_64VcpuConfig;

/// Handle representing the in-kernel x86-64 interrupt controller (PIC + IOAPIC + LAPIC + PIT2).
#[derive(Debug)]
pub struct X86_64IrqChip {
    pub(super) xsave_size: usize,
    pub(super) save_msrs: Vec<u32>,
    machine_view: Vec<u8>,
    boot_state_set: AtomicBool,
}

/// Initial register state of the boot vCPU.
///
/// [`MachineArch::set_boot_state`] is single-shot on x86-64: after a call
/// succeeds on a machine, any further call on the same machine returns
/// [`PlatformError::InvalidArgument`]. A call that fails its checks before
/// changing vCPU state does not consume that shot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X86_64BootState {
    /// Initial instruction pointer.
    pub rip: u64,
    /// Initial `rsi` value (e.g. boot parameters pointer).
    pub rsi: u64,
    /// `None`: 16-bit real mode at `rip`. `Some`: 64-bit mode with paging on.
    pub long_mode: Option<X86_64LongMode>,
}

/// What 64-bit entry needs beyond `rip` and `rsi`. The tables these point at
/// are in guest RAM and are the caller's to write.
///
/// A table entry or descriptor-table address that leads outside RAM makes the
/// guest fault without end. `run` then returns only when the vCPU is kicked, as
/// for any guest loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X86_64LongMode {
    /// Guest physical address of the top-level page table; must be 4 KiB
    /// aligned and lie wholly inside one registered RAM slot.
    pub cr3: u64,
    /// Linear address (equal to the guest physical address under the identity
    /// map the caller writes) of a descriptor table whose selector `0x10` is a
    /// flat 64-bit code segment and `0x18` a flat data segment.
    pub gdt_base: u64,
    /// Byte limit (size minus one) of the descriptor table at `gdt_base`.
    pub gdt_limit: u16,
    /// Initial stack pointer.
    pub rsp: u64,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<Machine<X86_64>>;
};

const fn long_mode_cs_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0xffff_ffff,
        selector: LONG_MODE_CS_SELECTOR,
        typ: 11,
        present: 1,
        dpl: 0,
        db: 0,
        s: 1,
        l: 1,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

const fn long_mode_data_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0xffff_ffff,
        selector: LONG_MODE_DATA_SELECTOR,
        typ: 3,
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

const fn long_mode_tr_segment() -> KvmSegment {
    KvmSegment {
        base: 0,
        limit: 0xffff,
        selector: 0,
        typ: 11,
        present: 1,
        dpl: 0,
        db: 0,
        s: 0,
        l: 0,
        g: 0,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

/// Adjust a Vivid x86-64 vCPU's CPUID table from `KVM_GET_SUPPORTED_CPUID`:
/// - set per-vCPU APIC IDs (`0x0000_0001`, `0x0000_000b`, `0x0000_001f`) and hypervisor /
///   TSC-deadline bits;
/// - mask hardware PMU advertisement (Intel `0x0000_0001.ECX[PDCM]` + leaf `0x0000_000a`, AMD
///   `0x8000_0001.ECX[PerfCtrExt*]` + leaf `0x8000_0022`) so guests do not program unsaved,
///   host-dependent PMU MSRs across snapshots (#2847).
fn configure_vcpu_cpuid(cpuid: &mut [KvmCpuidEntry2], vcpu_idx: u32, tsc_deadline: u32) {
    for entry in cpuid {
        match entry.function {
            0x0000_0001 => {
                entry.ebx = (entry.ebx & 0x00ff_ffff) | ((vcpu_idx & 0xff) << 24);
                // KVM in Linux 6.1 and 6.6 leaves the hypervisor bit out of its supported
                // set; without it a guest never looks for the KVM leaves.
                entry.ecx = (entry.ecx & !CPUID_1_ECX_PDCM) | tsc_deadline | CPUID_1_ECX_HYPERVISOR;
            }
            0x0000_000a | 0x8000_0022 => {
                entry.eax = 0;
                entry.ebx = 0;
                entry.ecx = 0;
                entry.edx = 0;
            }
            0x0000_000b | 0x0000_001f => {
                entry.edx = vcpu_idx;
            }
            0x8000_0001 => {
                entry.ecx &= !CPUID_EXT1_ECX_PMU_MASK;
            }
            _ => {}
        }
    }
}

fn apply_boot_state(vcpu: &VcpuGuard<'_>, boot: &X86_64BootState) -> Result<(), PlatformError> {
    let mut sregs = KvmSregs::default();
    kvm_ioctl(vcpu.as_raw_fd(), KVM_GET_SREGS, (&raw mut sregs) as c_long)
        .map_err(errno_to_platform_error)?;

    let rsp = match boot.long_mode {
        None => {
            sregs.cs.base = 0;
            sregs.cs.selector = 0;
            0
        }
        Some(lm) => {
            sregs.cr0 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_AM | CR0_PG;
            sregs.cr3 = lm.cr3;
            sregs.cr4 = CR4_PAE;
            sregs.efer = EFER_LME | EFER_LMA;
            sregs.cs = long_mode_cs_segment();
            let data = long_mode_data_segment();
            sregs.ds = data;
            sregs.es = data;
            sregs.ss = data;
            sregs.fs = data;
            sregs.gs = data;
            sregs.tr = long_mode_tr_segment();
            sregs.gdt = KvmDtable {
                base: lm.gdt_base,
                limit: lm.gdt_limit,
                padding: [0; 3],
            };
            lm.rsp
        }
    };

    kvm_ioctl(
        vcpu.as_raw_fd(),
        KVM_SET_SREGS,
        (&raw const sregs) as c_long,
    )
    .map_err(errno_to_platform_error)?;

    let regs = KvmRegs {
        rip: boot.rip,
        rsi: boot.rsi,
        rsp,
        rflags: 2,
        ..KvmRegs::default()
    };
    kvm_ioctl(vcpu.as_raw_fd(), KVM_SET_REGS, (&raw const regs) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn set_vcpu_boot_state(
    vcpu: &VcpuFd,
    boot: &X86_64BootState,
) -> Result<(), PlatformError> {
    let guard = vcpu.lock()?;
    if vcpu.has_run() {
        return Err(PlatformError::InvalidArgument);
    }
    apply_boot_state(&guard, boot)
}

impl MachineArch for X86_64 {
    type VmConfig = X86_64VmConfig;
    type VcpuConfig = X86_64VcpuConfig;
    type IrqChip = X86_64IrqChip;
    type BootState = X86_64BootState;

    fn build(
        kvm: &Kvm,
        vm_cfg: &Self::VmConfig,
        vcpus: &[Self::VcpuConfig],
    ) -> Result<Machine<Self>, PlatformError> {
        if vcpus.is_empty() || vcpus.len() > 255 {
            return Err(PlatformError::InvalidArgument);
        }
        if kvm.check_extension(KVM_CAP_IMMEDIATE_EXIT) <= 0 {
            return Err(PlatformError::Unsupported);
        }
        let vm = kvm.create_vm(0)?;
        let dirty_ring_bytes = vm.enable_dirty_ring().ok_or(PlatformError::Unsupported)?;
        super::ensure_kick_signal_handler()?;

        kvm_ioctl(vm.as_raw_fd(), KVM_SET_TSS_ADDR, TSS_ADDR as c_long)
            .map_err(errno_to_platform_error)?;
        let id_map_addr = IDENTITY_MAP_ADDR;
        kvm_ioctl(
            vm.as_raw_fd(),
            KVM_SET_IDENTITY_MAP_ADDR,
            (&raw const id_map_addr) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        kvm_ioctl(vm.as_raw_fd(), KVM_CREATE_IRQCHIP, 0).map_err(errno_to_platform_error)?;
        let pit = KvmPitConfig {
            flags: KVM_PIT_SPEAKER_DUMMY,
            pad: [0; 15],
        };
        kvm_ioctl(vm.as_raw_fd(), KVM_CREATE_PIT2, (&raw const pit) as c_long)
            .map_err(errno_to_platform_error)?;

        let mmap_size = kvm.vcpu_mmap_size()?;
        let supported_cpuid = query_supported_cpuid(kvm.as_raw_fd())?;
        // KVM_GET_SUPPORTED_CPUID leaves this bit out because it depends on the in-kernel LAPIC.
        let tsc_deadline = if kvm.check_extension(KVM_CAP_TSC_DEADLINE_TIMER) > 0 {
            CPUID_1_ECX_TSC_DEADLINE
        } else {
            0
        };

        let mut bsp_cpuid = Vec::new();
        let mut save_msrs = Vec::new();
        let mut vcpu_fds = Vec::with_capacity(vcpus.len());
        for idx in 0..vcpus.len() {
            let i = u32::try_from(idx).map_err(|_| PlatformError::InvalidArgument)?;
            let vcpu_fd = vm.create_vcpu(i).map_err(errno_to_platform_error)?;
            let run =
                RunPage::map(vcpu_fd.as_raw_fd(), mmap_size).map_err(errno_to_platform_error)?;
            let dirty_ring = VcpuDirtyRing::map(vcpu_fd.as_raw_fd(), dirty_ring_bytes)
                .map_err(errno_to_platform_error)?;

            let mut cpuid = supported_cpuid.clone();
            configure_vcpu_cpuid(&mut cpuid, i, tsc_deadline);
            set_vcpu_cpuid(vcpu_fd.as_raw_fd(), &cpuid)?;

            if i == 0 {
                // vCPU 0 already has both per-vCPU APIC ID fields cleared.
                bsp_cpuid = cpuid;
                save_msrs = query_save_msrs(kvm.as_raw_fd(), vcpu_fd.as_raw_fd())?;
            }

            vcpu_fds.push(VcpuFd::new(
                vcpu_fd,
                i,
                run,
                dirty_ring,
                vm.ram_slots_handle(),
            ));
        }

        let (xsave_size, _) = vm_xsave_size(&vm)?;
        let machine_view =
            super::machine_view::encode(&mut bsp_cpuid, &save_msrs, xsave_size as u32);
        Ok(Machine {
            vcpus: vcpu_fds,
            irqchip: X86_64IrqChip {
                xsave_size,
                save_msrs,
                machine_view,
                boot_state_set: AtomicBool::new(false),
            },
            config: (vm_cfg.clone(), vcpus.to_vec()),
            vm,
        })
    }

    fn set_boot_state(m: &Machine<Self>, boot: &Self::BootState) -> Result<(), PlatformError> {
        if m.vcpus.is_empty() {
            return Err(PlatformError::InvalidArgument);
        }
        let mut guards = Vec::with_capacity(m.vcpus.len());
        for vcpu in &m.vcpus {
            guards.push(vcpu.lock()?);
        }
        if m.vcpus.iter().any(VcpuFd::has_run) || m.irqchip.boot_state_set.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        if let Some(lm) = boot.long_mode
            && (!lm.cr3.is_multiple_of(PAGE_SIZE) || !m.vm.contains_ram_range(lm.cr3, PAGE_SIZE))
        {
            return Err(PlatformError::InvalidArgument);
        }
        apply_boot_state(&guards[0], boot)?;
        m.irqchip.boot_state_set.store(true, Ordering::Release);
        Ok(())
    }

    fn irq_line(_chip: &Self::IrqChip, device_index: u32) -> Option<u32> {
        // ISA lines nothing else in the machine uses.
        const LINES: [u32; 6] = [5, 6, 7, 9, 10, 11];
        LINES.get(usize::try_from(device_index).ok()?).copied()
    }

    fn encode_config(vm: &Self::VmConfig, vcpus: &[Self::VcpuConfig], out: &mut Vec<u8>) {
        encode_config(vm, vcpus, out);
    }

    fn decode_config(
        bytes: &[u8],
    ) -> Result<(Self::VmConfig, Vec<Self::VcpuConfig>), PlatformError> {
        decode_config(bytes)
    }

    fn flush_to_guest_ram(m: &Machine<Self>) -> Result<(), PlatformError> {
        flush_to_guest_ram(m)
    }

    fn save(m: &Machine<Self>, out: &mut Vec<u8>) -> Result<(), PlatformError> {
        save(m, out)
    }

    fn machine_view(m: &Machine<Self>) -> &[u8] {
        &m.irqchip.machine_view
    }

    fn prepare_restore(
        m: &Machine<Self>,
        view: &[u8],
        state: &[u8],
    ) -> Result<(), MachineRestoreError> {
        super::machine_view::compare(view, Self::machine_view(m))?;
        super::machine_state::prepare_restore(m, state)
    }

    fn restore_state(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError> {
        restore(m, state)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rvisor_kernel_core::Host;

    use crate::host::{BackingRegistry, LinuxHost};

    use super::super::super::guest_ram::GuestRam;
    use super::super::super::machine::VmExit;
    use super::super::super::sys::EINVAL;
    use super::*;

    #[test]
    fn machine_x86_64_irqchip_after_vcpu_is_refused_by_kvm() {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping KVM test: /dev/kvm not available on this host");
                return;
            }
            Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
        };
        let vm = kvm.create_vm(0).expect("create_vm");
        let _vcpu = vm.create_vcpu(0).expect("create_vcpu");
        let err = kvm_ioctl(vm.as_raw_fd(), KVM_CREATE_IRQCHIP, 0)
            .expect_err("KVM_CREATE_IRQCHIP after KVM_CREATE_VCPU must fail");
        assert_eq!(err, EINVAL);
    }

    #[test]
    fn vcpu_fd_returns_halt_without_irqchip() {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping KVM test: /dev/kvm not available on this host");
                return;
            }
            Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
        };
        let vm = kvm.create_vm(0).expect("create_vm");
        let Some(ring_bytes) = vm.enable_dirty_ring() else {
            eprintln!("skipping KVM test: dirty ring not available on this host");
            return;
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(8192).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        vm.set_ram(0, 0, &ram, false).expect("set_ram");
        ram.write(0x1000, &[0xf4]).expect("write hlt"); // hlt

        let mmap_size = kvm.vcpu_mmap_size().expect("vcpu_mmap_size");
        let raw_vcpu = vm.create_vcpu(0).expect("create_vcpu");
        let run = RunPage::map(raw_vcpu.as_raw_fd(), mmap_size).expect("RunPage::map");
        let dirty_ring =
            VcpuDirtyRing::map(raw_vcpu.as_raw_fd(), ring_bytes).expect("VcpuDirtyRing::map");
        let vcpu = VcpuFd::new(raw_vcpu, 0, run, dirty_ring, vm.ram_slots_handle());
        set_vcpu_boot_state(
            &vcpu,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_vcpu_boot_state");

        // A signal pending for the process (another test's child exiting) can end a run early.
        let exit = (0..100)
            .map(|_| vcpu.run().expect("run"))
            .find(|exit| *exit != VmExit::Interrupted);
        assert_eq!(exit, Some(VmExit::Halt));

        drop(vcpu);
        drop(vm);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn kicker_keeps_ram_mapping_alive_until_dropped() {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping KVM test: /dev/kvm not available on this host");
                return;
            }
            Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(8192).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let weak = ram.downgrade_mapping();

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        let kicker = machine.vcpus[0].kicker();

        drop(machine);
        drop(ram);
        assert!(
            weak.upgrade().is_some(),
            "RAM mapping must stay alive while Kicker holds the run page"
        );
        assert_eq!(weak.strong_count(), 1);

        drop(kicker);
        assert!(
            weak.upgrade().is_none(),
            "RAM mapping must be released once Kicker is dropped"
        );
        assert_eq!(weak.strong_count(), 0);

        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn configure_vcpu_cpuid_masks_pmu_and_sets_vcpu_fields() {
        let mut entries = [
            KvmCpuidEntry2 {
                function: 0x0000_0001,
                ebx: 0xff12_3456,
                ecx: CPUID_1_ECX_PDCM | (1 << 20), // PDCM + SSE4.2
                edx: 0x078b_fbff,
                ..Default::default()
            },
            KvmCpuidEntry2 {
                function: 0x0000_000a,
                eax: 0x0730_0404,
                ebx: 0x0000_007f,
                ecx: 0x0000_000f,
                edx: 0x0000_0603,
                ..Default::default()
            },
            KvmCpuidEntry2 {
                function: 0x0000_000b,
                edx: 99,
                ..Default::default()
            },
            KvmCpuidEntry2 {
                function: 0x0000_001f,
                edx: 99,
                ..Default::default()
            },
            KvmCpuidEntry2 {
                function: 0x8000_0001,
                ecx: CPUID_EXT1_ECX_PMU_MASK | (1 << 22) | (1 << 0), // PMU bits + TopoExt + LAHF
                edx: 0x2fd3_fbff,
                ..Default::default()
            },
            KvmCpuidEntry2 {
                function: 0x8000_0022,
                eax: 0x0000_0003,
                ebx: 0x0004_0006,
                ecx: 0x0000_0001,
                edx: 0x0000_0002,
                ..Default::default()
            },
        ];

        configure_vcpu_cpuid(&mut entries, 3, CPUID_1_ECX_TSC_DEADLINE);

        assert_eq!(entries[0].ebx, 0x0312_3456);
        assert_eq!(
            entries[0].ecx,
            (1 << 20) | CPUID_1_ECX_TSC_DEADLINE | CPUID_1_ECX_HYPERVISOR
        );
        assert_eq!(entries[0].ecx & CPUID_1_ECX_PDCM, 0);
        assert_eq!(
            (
                entries[1].eax,
                entries[1].ebx,
                entries[1].ecx,
                entries[1].edx
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(entries[2].edx, 3);
        assert_eq!(entries[3].edx, 3);
        assert_eq!(entries[4].ecx, (1 << 22) | (1 << 0));
        assert_eq!(entries[4].edx, 0x2fd3_fbff);
        assert_eq!(
            (
                entries[5].eax,
                entries[5].ebx,
                entries[5].ecx,
                entries[5].edx
            ),
            (0, 0, 0, 0)
        );
    }
}
