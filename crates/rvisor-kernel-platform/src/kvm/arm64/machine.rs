//! Linux arm64 [`MachineArch`] implementation for full-VM KVM guests.

use core::ffi::{c_int, c_long};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;

use rvisor_kernel_abi::signal::{KernelSigAction, SIGSET_SIZE, SIGUSR1, SigSet};
use rvisor_kernel_core::PlatformError;

use super::super::dirty_ring::VcpuDirtyRing;
use super::super::machine::{Machine, MachineArch, MachineRestoreError, VcpuFd, VcpuGuard};
use super::super::sys::{
    EINVAL, ENODEV, KVM_CAP_IMMEDIATE_EXIT, KVM_SET_DEVICE_ATTR, KvmDeviceAttr,
    errno_to_platform_error, kvm_ioctl,
};
use super::super::vm::{Kvm, RamSlots, RunPage};
use super::uapi::{
    KVM_ARM_PREFERRED_TARGET, KVM_ARM_VCPU_INIT, KVM_ARM_VCPU_POWER_OFF, KVM_ARM_VCPU_PSCI_0_2,
    KVM_CAP_ARM_INJECT_EXT_DABT, KVM_CAP_ARM_NISV_TO_USER, KVM_CAP_ARM_PSCI_0_2,
    KVM_CAP_ARM_VM_IPA_SIZE, KVM_CAP_IOEVENTFD, KVM_CAP_IRQFD, KVM_CAP_MAX_VCPUS,
    KVM_CREATE_DEVICE, KVM_DEV_ARM_VGIC_CTRL_INIT, KVM_DEV_ARM_VGIC_GRP_ADDR,
    KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, KVM_DEV_TYPE_ARM_VGIC_V3,
    KVM_GET_ONE_REG, KVM_REG_ARM64_CORE_PC, KVM_REG_ARM64_CORE_X0, KVM_REG_ARM64_SYSREG_MPIDR_EL1,
    KVM_SET_ONE_REG, KVM_SET_VCPU_EVENTS, KVM_VGIC_V3_ADDR_TYPE_DIST, KVM_VGIC_V3_ADDR_TYPE_REDIST,
    KvmCreateDevice, KvmOneReg, KvmVcpuEvents, KvmVcpuInit, MPIDR_AFFINITY_MASK,
};

pub(super) const SPI_COUNT: u32 = 96;
const GIC_NR_IRQS: u32 = 32 + SPI_COUNT;
const GIC_ALIGN: u64 = 64 * 1024;
const GIC_DIST_SIZE: u64 = 64 * 1024;
const GIC_REDIST_STRIDE: u64 = 2 * 64 * 1024;

/// Linux arm64 KVM machine architecture marker.
pub struct Arm64;

/// VM-wide configuration for an arm64 KVM machine.
///
/// The redistributor region is one contiguous region of `2 * 64 KiB` per vCPU
/// starting at `gic_redist_addr`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arm64VmConfig {
    /// Guest intermediate physical address width in bits (`>= 32`).
    pub ipa_bits: u8,
    /// Guest-physical base address of the GICv3 distributor (64 KiB aligned).
    pub gic_dist_addr: u64,
    /// Guest-physical base address of the GICv3 redistributors (64 KiB aligned).
    pub gic_redist_addr: u64,
}

/// Per-vCPU configuration for an arm64 KVM machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arm64VcpuConfig;

/// Handle owning the in-kernel arm64 vGICv3 device descriptor.
pub struct Arm64IrqChip {
    // Must close before `_ram_slots`: the device descriptor pins the kernel VM and its memslots.
    fd: OwnedFd,
    _ram_slots: RamSlots,
    machine_view: Vec<u8>,
}

impl Arm64IrqChip {
    #[inline]
    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl core::fmt::Debug for Arm64IrqChip {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Arm64IrqChip").finish_non_exhaustive()
    }
}

/// Initial boot register state for an arm64 KVM vCPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arm64BootState {
    /// Initial program counter (`pc`).
    pub pc: u64,
    /// Initial `x0` value (device tree address in the Linux arm64 boot protocol).
    pub x0: u64,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<Machine<Arm64>>;
};

extern "C" fn kick_sigusr1_handler(_sig: c_int) {}

static KICK_SIGNAL_INIT: OnceLock<Result<(), i32>> = OnceLock::new();

fn ensure_kick_signal_handler() -> Result<(), PlatformError> {
    let res = KICK_SIGNAL_INIT.get_or_init(|| {
        let act = KernelSigAction {
            handler: kick_sigusr1_handler as *const () as usize as u64,
            // Omit SA_RESTART so KVM_RUN returns -EINTR, and omit SA_RESTORER so the arm64 kernel supplies its trampoline.
            flags: 0,
            restorer: 0,
            mask: SigSet::EMPTY,
        };
        // SAFETY: `act` matches the Linux arm64 kernel `struct sigaction` ABI (`sizeof(sigset_t) == 8`)
        // and `kick_sigusr1_handler` is a no-op async-signal-safe function.
        crate::sys::decode_ret(unsafe {
            crate::sys::syscall4(
                crate::sys::SYS_RT_SIGACTION,
                SIGUSR1 as usize,
                (&raw const act) as usize,
                0,
                SIGSET_SIZE,
            )
        })
        .map(|_| ())
    });
    (*res).map_err(errno_to_platform_error)
}

fn set_one_reg(vcpu: &VcpuGuard<'_>, id: u64, value: u64) -> Result<(), PlatformError> {
    let req = KvmOneReg {
        id,
        addr: (&raw const value) as usize as u64,
    };
    kvm_ioctl(
        vcpu.as_raw_fd(),
        KVM_SET_ONE_REG,
        (&raw const req) as c_long,
    )
    .map_err(errno_to_platform_error)?;
    Ok(())
}

fn get_one_reg(vcpu: &VcpuGuard<'_>, id: u64) -> Result<u64, PlatformError> {
    let mut value: u64 = 0;
    let req = KvmOneReg {
        id,
        addr: (&raw mut value) as usize as u64,
    };
    kvm_ioctl(
        vcpu.as_raw_fd(),
        KVM_GET_ONE_REG,
        (&raw const req) as c_long,
    )
    .map_err(errno_to_platform_error)?;
    Ok(value)
}

fn set_device_attr(fd: RawFd, group: u32, attr: u64, addr: u64) -> Result<(), PlatformError> {
    let dev_attr = KvmDeviceAttr {
        flags: 0,
        group,
        attr,
        addr,
    };
    kvm_ioctl(fd, KVM_SET_DEVICE_ATTR, (&raw const dev_attr) as c_long)
        .map_err(errno_to_platform_error)?;
    Ok(())
}

impl Arm64 {
    /// Reads `MPIDR_EL1` from `vcpu` and returns its affinity fields (`Aff3..Aff0`).
    pub fn mpidr(vcpu: &VcpuFd) -> Result<u64, PlatformError> {
        let guard = vcpu.lock()?;
        let raw = get_one_reg(&guard, KVM_REG_ARM64_SYSREG_MPIDR_EL1)?;
        Ok(raw & MPIDR_AFFINITY_MASK)
    }

    /// Injects a synchronous external data abort at the address of the
    /// `VmExit::Nisv` that `vcpu` has just returned: KVM takes the address from
    /// the exiting fault.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] unless the last exit of
    /// `vcpu` was `VmExit::Nisv` and neither `run`, `settle` nor an earlier
    /// injection has followed it, and while `vcpu` is inside [`VcpuFd::run`].
    pub fn inject_external_data_abort(vcpu: &VcpuFd) -> Result<(), PlatformError> {
        let mut guard = vcpu.lock()?;
        if !guard.is_nisv() {
            return Err(PlatformError::InvalidArgument);
        }
        // A zero `serror_pending` leaves a pending SError as it is.
        let events = KvmVcpuEvents {
            ext_dabt_pending: 1,
            ..KvmVcpuEvents::default()
        };
        kvm_ioctl(
            guard.as_raw_fd(),
            KVM_SET_VCPU_EVENTS,
            (&raw const events) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        // Clear the NISV latch only after KVM accepts the event injection so a
        // failed ioctl does not silently lose the pending abort state.
        guard.clear_nisv();
        Ok(())
    }
}

impl MachineArch for Arm64 {
    type VmConfig = Arm64VmConfig;
    type VcpuConfig = Arm64VcpuConfig;
    type IrqChip = Arm64IrqChip;
    type BootState = Arm64BootState;

    fn build(
        kvm: &Kvm,
        vm_cfg: &Self::VmConfig,
        vcpus: &[Self::VcpuConfig],
    ) -> Result<Machine<Self>, PlatformError> {
        if vcpus.is_empty() || vm_cfg.ipa_bits < 32 {
            return Err(PlatformError::InvalidArgument);
        }
        if kvm.check_extension(KVM_CAP_IMMEDIATE_EXIT) <= 0
            || kvm.check_extension(KVM_CAP_ARM_PSCI_0_2) <= 0
            || kvm.check_extension(KVM_CAP_IRQFD) <= 0
            || kvm.check_extension(KVM_CAP_IOEVENTFD) <= 0
            || kvm.check_extension(KVM_CAP_ARM_NISV_TO_USER) <= 0
            || kvm.check_extension(KVM_CAP_ARM_INJECT_EXT_DABT) <= 0
            || kvm.check_extension(KVM_CAP_ARM_VM_IPA_SIZE) < c_long::from(vm_cfg.ipa_bits)
        {
            return Err(PlatformError::Unsupported);
        }

        let nr_vcpus = u32::try_from(vcpus.len()).map_err(|_| PlatformError::InvalidArgument)?;
        if c_long::from(nr_vcpus) > kvm.check_extension(KVM_CAP_MAX_VCPUS) {
            return Err(PlatformError::InvalidArgument);
        }
        let redist_size = u64::from(nr_vcpus)
            .checked_mul(GIC_REDIST_STRIDE)
            .ok_or(PlatformError::InvalidArgument)?;
        if !vm_cfg.gic_dist_addr.is_multiple_of(GIC_ALIGN)
            || !vm_cfg.gic_redist_addr.is_multiple_of(GIC_ALIGN)
        {
            return Err(PlatformError::InvalidArgument);
        }
        let dist_end = vm_cfg
            .gic_dist_addr
            .checked_add(GIC_DIST_SIZE)
            .ok_or(PlatformError::InvalidArgument)?;
        let redist_end = vm_cfg
            .gic_redist_addr
            .checked_add(redist_size)
            .ok_or(PlatformError::InvalidArgument)?;
        let ipa_limit = 1u64
            .checked_shl(u32::from(vm_cfg.ipa_bits))
            .ok_or(PlatformError::InvalidArgument)?;
        if dist_end > ipa_limit || redist_end > ipa_limit {
            return Err(PlatformError::InvalidArgument);
        }
        if vm_cfg.gic_dist_addr < redist_end && vm_cfg.gic_redist_addr < dist_end {
            return Err(PlatformError::InvalidArgument);
        }

        let vm = kvm.create_vm(c_long::from(vm_cfg.ipa_bits))?;
        let dirty_ring_bytes = vm.enable_dirty_ring().ok_or(PlatformError::Unsupported)?;
        // Kernels before the upstream fix treat a ring-only memslot as untracked in stage-2 faults.
        vm.enable_dirty_ring_with_bitmap()?;
        vm.enable_cap(KVM_CAP_ARM_NISV_TO_USER as u32, [0; 4])?;
        ensure_kick_signal_handler()?;

        let mmap_size = kvm.vcpu_mmap_size()?;
        let mut boot_init = KvmVcpuInit::default();
        kvm_ioctl(
            vm.as_raw_fd(),
            KVM_ARM_PREFERRED_TARGET,
            (&raw mut boot_init) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        boot_init.features[0] |= 1u32 << KVM_ARM_VCPU_PSCI_0_2;
        let mut vcpu_fds = Vec::with_capacity(vcpus.len());
        for i in 0..nr_vcpus {
            let vcpu_fd = vm.create_vcpu(i).map_err(errno_to_platform_error)?;
            let run =
                RunPage::map(vcpu_fd.as_raw_fd(), mmap_size).map_err(errno_to_platform_error)?;
            let dirty_ring = VcpuDirtyRing::map(vcpu_fd.as_raw_fd(), dirty_ring_bytes)
                .map_err(errno_to_platform_error)?;
            let mut init = boot_init;
            if i != 0 {
                init.features[0] |= 1u32 << KVM_ARM_VCPU_POWER_OFF;
            }
            kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_ARM_VCPU_INIT,
                (&raw const init) as c_long,
            )
            .map_err(errno_to_platform_error)?;
            vcpu_fds.push(VcpuFd::new(
                vcpu_fd,
                i,
                run,
                dirty_ring,
                vm.ram_slots_handle(),
            ));
        }

        let mut create_dev = KvmCreateDevice {
            dev_type: KVM_DEV_TYPE_ARM_VGIC_V3,
            fd: 0,
            flags: 0,
        };
        kvm_ioctl(
            vm.as_raw_fd(),
            KVM_CREATE_DEVICE,
            (&raw mut create_dev) as c_long,
        )
        .map_err(|err| match err {
            ENODEV => PlatformError::Unsupported,
            other => errno_to_platform_error(other),
        })?;
        let raw_gic_fd =
            RawFd::try_from(create_dev.fd).map_err(|_| PlatformError::Backend(EINVAL))?;
        // SAFETY: `KVM_CREATE_DEVICE` succeeded and returned a fresh owned device fd.
        let gic_fd = unsafe { OwnedFd::from_raw_fd(raw_gic_fd) };

        let dist_addr = vm_cfg.gic_dist_addr;
        set_device_attr(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_DIST,
            (&raw const dist_addr) as usize as u64,
        )?;
        let redist_addr = vm_cfg.gic_redist_addr;
        set_device_attr(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_REDIST,
            (&raw const redist_addr) as usize as u64,
        )?;
        let nr_irqs = GIC_NR_IRQS;
        set_device_attr(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
            0,
            (&raw const nr_irqs) as usize as u64,
        )?;
        set_device_attr(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_VGIC_CTRL_INIT,
            0,
        )?;

        let machine_view = super::machine_view::read(
            &boot_init,
            vcpu_fds[0].lock()?.as_raw_fd(),
            gic_fd.as_raw_fd(),
        )?;
        let irqchip = Arm64IrqChip {
            fd: gic_fd,
            _ram_slots: vm.ram_slots_handle(),
            machine_view,
        };
        Ok(Machine {
            vcpus: vcpu_fds,
            irqchip,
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
        if m.vcpus.iter().any(VcpuFd::has_run) {
            return Err(PlatformError::InvalidArgument);
        }
        set_one_reg(&guards[0], KVM_REG_ARM64_CORE_PC, boot.pc)?;
        set_one_reg(&guards[0], KVM_REG_ARM64_CORE_X0, boot.x0)?;
        Ok(())
    }

    /// Returns the SPI number for `device_index` (`0..96`).
    ///
    /// The returned line is the SPI number, which is both the `KVM_IRQFD` GSI
    /// and the number a device tree `interrupts` cell carries; the INTID is
    /// `32 + line`. An `irqfd` without a resample descriptor pulses the line,
    /// and only an edge-triggered SPI latches a pulse, so the device tree must
    /// declare the interrupt edge-triggered.
    fn irq_line(_chip: &Self::IrqChip, device_index: u32) -> Option<u32> {
        if device_index < SPI_COUNT {
            Some(device_index)
        } else {
            None
        }
    }

    fn encode_config(vm: &Self::VmConfig, vcpus: &[Self::VcpuConfig], out: &mut Vec<u8>) {
        super::machine_state::encode_config(vm, vcpus, out);
    }

    fn decode_config(
        bytes: &[u8],
    ) -> Result<(Self::VmConfig, Vec<Self::VcpuConfig>), PlatformError> {
        super::machine_state::decode_config(bytes)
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

    fn flush_to_guest_ram(m: &Machine<Self>) -> Result<(), PlatformError> {
        super::machine_state::flush_to_guest_ram(m)
    }

    fn save(m: &Machine<Self>, out: &mut Vec<u8>) -> Result<(), PlatformError> {
        super::machine_state::save(m, out)
    }

    fn restore_state(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError> {
        super::machine_state::restore(m, state)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rvisor_kernel_core::Host;

    use crate::host::{BackingRegistry, LinuxHost};

    use super::super::super::guest_ram::GuestRam;
    use super::super::super::machine::{DirtyPage, dirty_page_bytes};
    use super::super::uapi::KVM_GET_DEVICE_ATTR;
    use super::*;

    const TEST_RAM_GPA: u64 = 0x4000_0000;
    const TEST_RAM_LEN: usize = 64 * 1024;
    const TEST_VM_CFG: Arm64VmConfig = Arm64VmConfig {
        ipa_bits: 40,
        gic_dist_addr: 0x0800_0000,
        gic_redist_addr: 0x080a_0000,
    };

    // ITS UAPI and GITS_BASER constants (kept test-only: product code has no ITS).
    const KVM_DEV_TYPE_ARM_VGIC_ITS: u32 = 8;
    const KVM_VGIC_ITS_ADDR_TYPE: u64 = 4;
    const KVM_DEV_ARM_VGIC_GRP_ITS_REGS: u32 = 8;
    const KVM_DEV_ARM_ITS_SAVE_TABLES: u64 = 1;
    const TEST_ITS_ADDR: u64 = 0x0810_0000;
    const GITS_BASER_COLL_OFFSET: u64 = 0x0108;
    const GITS_BASER_VALID: u64 = 1u64 << 63;
    const GITS_BASER_TYPE_SHIFT: u32 = 56;
    const GITS_BASER_TYPE_MASK: u64 = 0x7 << GITS_BASER_TYPE_SHIFT;
    const GITS_BASER_TYPE_COLLECTION: u64 = 4;
    const GITS_BASER_PHYS_MASK: u64 = 0x0000_ffff_ffff_f000;

    fn get_device_attr_u64(fd: RawFd, group: u32, attr: u64) -> Result<u64, PlatformError> {
        let mut value = 0u64;
        let dev_attr = KvmDeviceAttr {
            flags: 0,
            group,
            attr,
            addr: (&raw mut value) as usize as u64,
        };
        kvm_ioctl(fd, KVM_GET_DEVICE_ATTR, (&raw const dev_attr) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(value)
    }

    fn try_kvm_machine() -> Option<(Kvm, Machine<Arm64>)> {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping arm64 KVM test: /dev/kvm not available on this host");
                return None;
            }
            Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
        };
        let machine = match Arm64::build(&kvm, &TEST_VM_CFG, &[Arm64VcpuConfig]) {
            Ok(machine) => machine,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping arm64 KVM test: Arm64::build unsupported on this host");
                return None;
            }
            Err(e) => panic!("unexpected Arm64::build() error: {e:?}"),
        };
        Some((kvm, machine))
    }

    #[test]
    fn kicker_keeps_ram_mapping_alive_until_dropped() {
        let Some((_kvm, machine)) = try_kvm_machine() else {
            return;
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(TEST_RAM_LEN).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let weak = {
            let mapping = ram.clone_mapping();
            Arc::downgrade(&mapping)
        };

        machine
            .vm
            .set_ram(0, TEST_RAM_GPA, &ram, false)
            .expect("set_ram");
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
    fn irqchip_keeps_ram_mapping_alive_until_dropped() {
        let Some((_kvm, machine)) = try_kvm_machine() else {
            return;
        };
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(TEST_RAM_LEN).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let weak = {
            let mapping = ram.clone_mapping();
            Arc::downgrade(&mapping)
        };

        machine
            .vm
            .set_ram(0, TEST_RAM_GPA, &ram, false)
            .expect("set_ram");
        let Machine {
            vcpus, irqchip, vm, ..
        } = machine;

        drop(vcpus);
        drop(vm);
        drop(ram);
        assert!(
            weak.upgrade().is_some(),
            "RAM mapping must stay alive while Arm64IrqChip holds the vGIC device fd"
        );
        assert_eq!(weak.strong_count(), 1);

        drop(irqchip);
        assert!(
            weak.upgrade().is_none(),
            "RAM mapping must be released once Arm64IrqChip is dropped"
        );
        assert_eq!(weak.strong_count(), 0);

        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn backup_bitmap_collects_its_save_tables_write() {
        let Some((_kvm, machine)) = try_kvm_machine() else {
            return;
        };

        let mut create_its = KvmCreateDevice {
            dev_type: KVM_DEV_TYPE_ARM_VGIC_ITS,
            fd: 0,
            flags: 0,
        };
        let its_fd = match kvm_ioctl(
            machine.vm.as_raw_fd(),
            KVM_CREATE_DEVICE,
            (&raw mut create_its) as c_long,
        ) {
            Ok(_) => {
                let raw = RawFd::try_from(create_its.fd).expect("valid ITS device fd");
                // SAFETY: `KVM_CREATE_DEVICE` succeeded and returned a fresh owned device fd.
                unsafe { OwnedFd::from_raw_fd(raw) }
            }
            Err(ENODEV) => {
                eprintln!(
                    "skipping arm64 ITS backup-bitmap test: KVM_DEV_TYPE_ARM_VGIC_ITS not available"
                );
                return;
            }
            Err(err) => {
                panic!("KVM_CREATE_DEVICE(KVM_DEV_TYPE_ARM_VGIC_ITS) failed with errno {err}");
            }
        };

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let table_offset: u64 = 64 * 1024;
        let ram_len: usize = 2 * 64 * 1024;
        let region = host.alloc_backing(ram_len).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        let sentinel = [0xa5u8; 16];
        ram.write(table_offset, &sentinel)
            .expect("seed sentinel bytes");
        machine
            .vm
            .set_ram(0, TEST_RAM_GPA, &ram, false)
            .expect("set_ram");

        let its_addr = TEST_ITS_ADDR;
        set_device_attr(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_ITS_ADDR_TYPE,
            (&raw const its_addr) as usize as u64,
        )
        .expect("set ITS base address");
        set_device_attr(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_VGIC_CTRL_INIT,
            0,
        )
        .expect("init ITS");

        let baser_before = get_device_attr_u64(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ITS_REGS,
            GITS_BASER_COLL_OFFSET,
        )
        .expect("read GITS_BASER1");
        assert_eq!(
            (baser_before & GITS_BASER_TYPE_MASK) >> GITS_BASER_TYPE_SHIFT,
            GITS_BASER_TYPE_COLLECTION,
            "GITS_BASER1 must be the collection table register"
        );
        assert_eq!(baser_before & GITS_BASER_VALID, 0);

        let table_gpa = TEST_RAM_GPA + table_offset;
        // 64 KiB-aligned GPA below 2^48 sits directly in bits [47:16] with Size = 0 (1 x 64 KiB page).
        let baser_new =
            (baser_before & !GITS_BASER_PHYS_MASK & !0xff) | GITS_BASER_VALID | table_gpa;
        set_device_attr(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ITS_REGS,
            GITS_BASER_COLL_OFFSET,
            (&raw const baser_new) as usize as u64,
        )
        .expect("write GITS_BASER1");
        let baser_after = get_device_attr_u64(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ITS_REGS,
            GITS_BASER_COLL_OFFSET,
        )
        .expect("read back GITS_BASER1");
        assert_ne!(baser_after & GITS_BASER_VALID, 0);
        assert_eq!(baser_after & GITS_BASER_PHYS_MASK, table_gpa);

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("initial take_dirty");
        assert!(
            dirty.is_empty(),
            "expected clean state before ITS save, got {dirty:?}"
        );

        set_device_attr(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_ITS_SAVE_TABLES,
            0,
        )
        .expect("KVM_DEV_ARM_ITS_SAVE_TABLES");

        let mut after_bytes = [0u8; 16];
        ram.read(table_offset, &mut after_bytes)
            .expect("read collection table entry");
        assert_eq!(
            &after_bytes[..8],
            &[0u8; 8],
            "ITS save must overwrite the first 8-byte CTE with the terminating zero entry"
        );
        assert_eq!(
            &after_bytes[8..],
            &sentinel[8..],
            "bytes past the 8-byte terminating CTE must remain untouched"
        );

        let expected_page = table_offset / dirty_page_bytes();
        machine
            .take_dirty(&mut dirty)
            .expect("take_dirty after ITS save");
        assert_eq!(
            dirty,
            vec![DirtyPage {
                slot: 0,
                page: expected_page,
            }],
            "backup bitmap must report exactly the page written by KVM_DEV_ARM_ITS_SAVE_TABLES"
        );

        dirty.clear();
        machine
            .take_dirty(&mut dirty)
            .expect("second take_dirty after ITS save");
        assert!(
            dirty.is_empty(),
            "second take_dirty must be empty after KVM_GET_DIRTY_LOG cleared the bitmap, got {dirty:?}"
        );

        // Verify a stop/start cycle drops any uncollected bitmap bits rather than carrying them over.
        set_device_attr(
            its_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_ITS_SAVE_TABLES,
            0,
        )
        .expect("second KVM_DEV_ARM_ITS_SAVE_TABLES");
        machine.stop_dirty_tracking().expect("stop_dirty_tracking");
        machine
            .start_dirty_tracking()
            .expect("restart start_dirty_tracking");
        machine
            .take_dirty(&mut dirty)
            .expect("take_dirty after restart");
        assert!(
            dirty.is_empty(),
            "restart must not report bitmap bits dirtied before stop_dirty_tracking, got {dirty:?}"
        );
        machine
            .stop_dirty_tracking()
            .expect("final stop_dirty_tracking");

        drop(its_fd);
        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    }
}
