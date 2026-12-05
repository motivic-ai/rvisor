//! Linux arm64 [`MachineArch`] implementation for full-VM KVM guests.

use core::ffi::{c_int, c_long};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;

use rvisor_kernel_abi::signal::{KernelSigAction, SIGSET_SIZE, SIGUSR1, SigSet};
use rvisor_kernel_core::PlatformError;

use super::super::dirty_ring::VcpuDirtyRing;
use super::super::machine::{Machine, MachineArch, MachineRestoreError, VcpuFd};
use super::super::sys::{
    EINVAL, ENODEV, KVM_CAP_IMMEDIATE_EXIT, errno_to_platform_error, kvm_ioctl,
};
use super::super::vm::{Kvm, RamSlots, RunPage};
use super::cpu_profile::Arm64CpuTag;
use super::machine_state::{get_one_reg_u64, set_one_reg_u64};
use super::uapi::{
    KVM_ARM_PREFERRED_TARGET, KVM_ARM_VCPU_INIT, KVM_ARM_VCPU_POWER_OFF, KVM_ARM_VCPU_PSCI_0_2,
    KVM_CAP_ARM_INJECT_EXT_DABT, KVM_CAP_ARM_NISV_TO_USER, KVM_CAP_ARM_PSCI_0_2,
    KVM_CAP_ARM_VM_IPA_SIZE, KVM_CAP_IOEVENTFD, KVM_CAP_IRQFD, KVM_CAP_MAX_VCPUS,
    KVM_CREATE_DEVICE, KVM_DEV_ARM_VGIC_CTRL_INIT, KVM_DEV_ARM_VGIC_GRP_ADDR,
    KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, KVM_DEV_TYPE_ARM_VGIC_V3,
    KVM_REG_ARM64_CORE_PC, KVM_REG_ARM64_CORE_X0, KVM_REG_ARM64_SYSREG_MPIDR_EL1,
    KVM_SET_VCPU_EVENTS, KVM_VGIC_V3_ADDR_TYPE_DIST, KVM_VGIC_V3_ADDR_TYPE_REDIST, KvmCreateDevice,
    KvmVcpuEvents, KvmVcpuInit, MPIDR_AFFINITY_MASK,
};
use super::vgic_state::{set_device_attr_raw, set_device_attr_u32, set_device_attr_u64};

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
    /// Optional vendor-scoped CPU generation tag (`#2156`, D11) whose `ID_AA64*`
    /// allowlist is verified and clamped on KVM vCPUs before `machine_view::read`.
    pub cpu_tag: Option<Arm64CpuTag>,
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

impl Arm64 {
    /// Probe host KVM for all strictly satisfied [`Arm64CpuTag`] generation profiles
    /// in deterministic ascending order.
    pub fn probe_cpu_tags(kvm: &Kvm) -> Result<Vec<Arm64CpuTag>, PlatformError> {
        super::cpu_profile::probe_supported_cpu_tags(kvm)
    }

    /// Reads `MPIDR_EL1` from `vcpu` and returns its affinity fields (`Aff3..Aff0`).
    pub fn mpidr(vcpu: &VcpuFd) -> Result<u64, PlatformError> {
        let guard = vcpu.lock()?;
        let raw = get_one_reg_u64(guard.as_raw_fd(), KVM_REG_ARM64_SYSREG_MPIDR_EL1)?;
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
        let host_ipa_raw = kvm.check_extension(KVM_CAP_ARM_VM_IPA_SIZE);
        if kvm.check_extension(KVM_CAP_IMMEDIATE_EXIT) <= 0
            || kvm.check_extension(KVM_CAP_ARM_PSCI_0_2) <= 0
            || kvm.check_extension(KVM_CAP_IRQFD) <= 0
            || kvm.check_extension(KVM_CAP_IOEVENTFD) <= 0
            || kvm.check_extension(KVM_CAP_ARM_NISV_TO_USER) <= 0
            || kvm.check_extension(KVM_CAP_ARM_INJECT_EXT_DABT) <= 0
            || host_ipa_raw < c_long::from(vm_cfg.ipa_bits)
        {
            return Err(PlatformError::Unsupported);
        }
        let host_ipa_bits = u8::try_from(host_ipa_raw).unwrap_or(vm_cfg.ipa_bits);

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

        if let Some(cpu_tag) = vm_cfg.cpu_tag {
            super::cpu_profile::apply_to_vcpu(
                vcpu_fds[0].lock()?.as_raw_fd(),
                host_ipa_bits.min(vm_cfg.ipa_bits),
                cpu_tag,
            )?;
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

        set_device_attr_u64(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_DIST,
            vm_cfg.gic_dist_addr,
        )?;
        set_device_attr_u64(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_REDIST,
            vm_cfg.gic_redist_addr,
        )?;
        set_device_attr_u32(
            gic_fd.as_raw_fd(),
            KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
            0,
            GIC_NR_IRQS,
        )?;
        set_device_attr_raw(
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
        set_one_reg_u64(guards[0].as_raw_fd(), KVM_REG_ARM64_CORE_PC, boot.pc)?;
        set_one_reg_u64(guards[0].as_raw_fd(), KVM_REG_ARM64_CORE_X0, boot.x0)?;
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

    fn prepare_rollback(
        m: &Machine<Self>,
        view: &[u8],
        state: &[u8],
    ) -> Result<(), MachineRestoreError> {
        super::rollback::prepare_rollback(m, view, state)
    }

    fn restore_state_in_place(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError> {
        super::rollback::restore_state_in_place(m, state)
    }
}

#[cfg(test)]
#[path = "machine_tests.rs"]
mod tests;
