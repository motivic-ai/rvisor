//! Instruction-set-neutral KVM machine, vCPU runner, and exit types.

mod dirty;
#[cfg(test)]
mod tests;
mod vcpu;

use rvisor_kernel_core::PlatformError;

use super::vm::{Kvm, Vm};

pub use dirty::{DirtyPage, dirty_page_bytes};
pub(super) use vcpu::VcpuGuard;
pub use vcpu::{Kicker, VcpuFd};

mod exclusive {
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicU8, Ordering};

    const IDLE: u8 = 0;
    const LOCKED: u8 = 1;
    const RUNNING: u8 = 2;

    pub(super) struct VcpuExclusive<T> {
        state: AtomicU8,
        data: UnsafeCell<T>,
    }

    // SAFETY: `T` is only accessed through `ExclusiveGuard`, and at most one
    // `ExclusiveGuard` can exist at any time (enforced by the atomic
    // `IDLE -> LOCKED/RUNNING` compare-exchange with `Acquire` ordering and
    // `Release` store on drop). Transferring `VcpuExclusive<T>` between threads
    // is sound whenever `T: Send`.
    unsafe impl<T: Send> Send for VcpuExclusive<T> {}

    // SAFETY: Sharing `&VcpuExclusive<T>` across threads only exposes `data`
    // while an `ExclusiveGuard` is held, and `Acquire`/`Release` edges on
    // `state` serialize all accesses across threads so no two threads ever
    // reference `data` concurrently. Because access is exclusive, `T: Send`
    // suffices for `Sync`.
    unsafe impl<T: Send> Sync for VcpuExclusive<T> {}

    pub(super) struct ExclusiveGuard<'a, T> {
        owner: &'a VcpuExclusive<T>,
    }

    impl<T> VcpuExclusive<T> {
        pub(super) const fn new(value: T) -> Self {
            Self {
                state: AtomicU8::new(IDLE),
                data: UnsafeCell::new(value),
            }
        }

        pub(super) fn try_lock(&self) -> Option<ExclusiveGuard<'_, T>> {
            self.state
                .compare_exchange(IDLE, LOCKED, Ordering::Acquire, Ordering::Relaxed)
                .ok()
                .map(|_| ExclusiveGuard { owner: self })
        }

        pub(super) fn try_lock_for_run(&self) -> Option<ExclusiveGuard<'_, T>> {
            self.state
                .compare_exchange(IDLE, RUNNING, Ordering::Acquire, Ordering::Relaxed)
                .ok()
                .map(|_| ExclusiveGuard { owner: self })
        }

        #[inline]
        pub(super) fn is_running(&self) -> bool {
            self.state.load(Ordering::Acquire) == RUNNING
        }
    }

    impl<T> ExclusiveGuard<'_, T> {
        #[inline]
        pub(super) fn get_mut(&mut self) -> &mut T {
            // SAFETY: Holding `ExclusiveGuard` guarantees exclusive access to
            // `self.owner.data` until this guard is dropped.
            unsafe { &mut *self.owner.data.get() }
        }
    }

    impl<T> Drop for ExclusiveGuard<'_, T> {
        fn drop(&mut self) {
            self.owner.state.store(IDLE, Ordering::Release);
        }
    }
}

/// A built KVM machine owning its vCPUs, interrupt controller handle,
/// construction configuration, and VM.
pub struct Machine<A: MachineArch + ?Sized> {
    /// Owned vCPU handles built in index order `0..vcpus.len()`.
    pub vcpus: Vec<VcpuFd>,
    /// Architecture-specific interrupt controller handle.
    pub irqchip: A::IrqChip,
    /// Configuration passed to [`MachineArch::build`], verified by [`MachineArch::restore`].
    pub config: (A::VmConfig, Vec<A::VcpuConfig>),
    /// Owned KVM virtual machine handle. Declared last because struct fields
    /// drop in declaration order, and the vCPUs and interrupt controller must
    /// close before the VM.
    pub vm: Vm,
}

/// Guest-visible machine property that prevents a restore.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineMismatch {
    Cpuid {
        leaf: u32,
        subleaf: u32,
        register: &'static str,
        saved: u32,
        host: u32,
    },
    MsrList,
    ExtendedStateSize {
        saved: u32,
        host: u32,
    },
    TscFrequency {
        saved: u32,
        host: Result<u32, PlatformError>,
    },
    /// Word 0 is the target, words 1 to 7 the feature words.
    VcpuInit {
        word: u32,
        saved: u32,
        host: u32,
    },
    RegisterList,
    Register {
        id: u64,
        saved: u64,
        host: u64,
    },
    Gic {
        register: &'static str,
        saved: u32,
        host: u32,
    },
}

impl core::fmt::Display for MachineMismatch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Cpuid {
                leaf,
                subleaf,
                register,
                saved,
                host,
            } => write!(
                f,
                "CPUID leaf {leaf:#x} subleaf {subleaf:#x} {register}: saved {saved:#x}, host {host:#x}"
            ),
            Self::MsrList => write!(f, "saved MSR list differs from host"),
            Self::ExtendedStateSize { saved, host } => write!(
                f,
                "extended-state size: saved {saved} bytes, host {host} bytes"
            ),
            Self::TscFrequency {
                saved,
                host: Ok(host),
            } => {
                write!(f, "TSC frequency: saved {saved} kHz, host {host} kHz")
            }
            Self::TscFrequency {
                saved,
                host: Err(err),
            } => {
                write!(
                    f,
                    "TSC frequency: saved {saved} kHz, host frequency unavailable ({err})"
                )
            }
            Self::VcpuInit { word, saved, host } => {
                write!(f, "vCPU init word {word}: saved {saved:#x}, host {host:#x}")
            }
            Self::RegisterList => write!(f, "saved register list differs from host"),
            Self::Register { id, saved, host } => {
                write!(f, "register {id:#x}: saved {saved:#x}, host {host:#x}")
            }
            Self::Gic {
                register,
                saved,
                host,
            } => write!(f, "{register}: saved {saved:#x}, host {host:#x}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineRestoreError {
    Platform(PlatformError),
    Mismatch(MachineMismatch),
}

impl From<PlatformError> for MachineRestoreError {
    fn from(err: PlatformError) -> Self {
        Self::Platform(err)
    }
}

/// Architecture-specific KVM machine construction and boot interface.
pub trait MachineArch {
    /// VM-wide configuration.
    type VmConfig: Clone + PartialEq;
    /// Per-vCPU configuration.
    type VcpuConfig: Clone + PartialEq;
    /// Interrupt controller handle produced by [`Self::build`].
    type IrqChip;
    /// Initial register/mode state loaded by [`Self::set_boot_state`].
    type BootState;

    /// Creates the VM, every vCPU and the interrupt controller in the order
    /// this ISA needs. `Vm::irqfd` and `Vm::ioeventfd` are valid only on what
    /// this returns. No vCPU is added later.
    fn build(
        kvm: &Kvm,
        vm: &Self::VmConfig,
        vcpus: &[Self::VcpuConfig],
    ) -> Result<Machine<Self>, PlatformError>;

    /// Gives the boot vCPU its entry state. The ISA decides which vCPUs it
    /// touches: on both ISAs only the boot vCPU gets an entry point and the
    /// others wait for the guest to start them. Fails if any vCPU is inside
    /// `run` or has ever entered the guest.
    fn set_boot_state(m: &Machine<Self>, boot: &Self::BootState) -> Result<(), PlatformError>;

    /// The interrupt line number to pass to `Vm::irqfd` for the
    /// `device_index`-th device.
    fn irq_line(chip: &Self::IrqChip, device_index: u32) -> Option<u32>;

    /// Versioned byte encoding of the configuration `build` takes. The monitor
    /// stores this beside the saved state and builds the destination machine
    /// from it.
    fn encode_config(vm: &Self::VmConfig, vcpus: &[Self::VcpuConfig], out: &mut Vec<u8>);

    /// Decodes a configuration produced by [`Self::encode_config`].
    fn decode_config(
        bytes: &[u8],
    ) -> Result<(Self::VmConfig, Vec<Self::VcpuConfig>), PlatformError>;

    /// Canonical bytes describing the built machine's guest-visible CPU model.
    fn machine_view(_m: &Machine<Self>) -> &[u8] {
        &[]
    }

    /// Checks the saved CPU model and prepares the machine before restoring RAM.
    fn prepare_restore(
        m: &Machine<Self>,
        view: &[u8],
        _state: &[u8],
    ) -> Result<(), MachineRestoreError> {
        if view != Self::machine_view(m) {
            return Err(PlatformError::InvalidArgument.into());
        }
        Ok(())
    }

    /// Every vCPU must be out of `run`. Writes whatever the interrupt
    /// controller keeps in guest RAM, so that the last pass over dirty RAM sees
    /// it. Nothing to do on x86-64.
    fn flush_to_guest_ram(m: &Machine<Self>) -> Result<(), PlatformError>;

    /// Every vCPU must be out of `run`. Appends one versioned blob: the
    /// configuration, then clock, interrupt controller and vCPU state in the
    /// order this ISA needs.
    fn save(m: &Machine<Self>, out: &mut Vec<u8>) -> Result<(), PlatformError>;

    /// Called once, on a freshly built machine whose vCPUs have never entered
    /// the guest. Refuses, before setting anything, a blob whose recorded
    /// configuration differs from `m.config`.
    fn restore(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError> {
        Self::prepare_restore(m, Self::machine_view(m), state).map_err(|err| match err {
            MachineRestoreError::Platform(e) => e,
            MachineRestoreError::Mismatch(_) => PlatformError::InvalidArgument,
        })?;
        Self::restore_state(m, state)
    }

    /// Restores the ISA state after [`Self::prepare_restore`] succeeds for the same blob.
    fn restore_state(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError>;

    /// Validates a saved CPU model and ISA state blob for **in-place rollback**
    /// onto a paused, settled machine whose vCPUs may already have executed guest
    /// code. Unlike [`Self::prepare_restore`], this accepts machines with
    /// `has_run() == true` provided every vCPU is parked and settled.
    fn prepare_rollback(
        m: &Machine<Self>,
        view: &[u8],
        _state: &[u8],
    ) -> Result<(), MachineRestoreError> {
        if view != Self::machine_view(m) {
            return Err(PlatformError::InvalidArgument.into());
        }
        Err(PlatformError::Unsupported.into())
    }

    /// Resets live vCPU, interrupt-controller, and timer state on a paused,
    /// settled machine and restores `state` in place, after
    /// [`Self::prepare_rollback`] succeeds for the same blob.
    fn rollback_state(m: &Machine<Self>, _state: &[u8]) -> Result<(), PlatformError> {
        let _ = m;
        Err(PlatformError::Unsupported)
    }

    /// Convenience wrapper calling [`Self::prepare_rollback`] (against `m`'s own
    /// [`Self::machine_view`]) followed by [`Self::rollback_state`].
    fn rollback(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError> {
        Self::prepare_rollback(m, Self::machine_view(m), state).map_err(|err| match err {
            MachineRestoreError::Platform(e) => e,
            MachineRestoreError::Mismatch(_) => PlatformError::InvalidArgument,
        })?;
        Self::rollback_state(m, state)
    }
}

/// Guest exit reason decoded from `struct kvm_run`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmExit {
    /// Guest MMIO read or write.
    Mmio {
        /// Guest physical address accessed.
        addr: u64,
        /// Access width in bytes (`1..=8`).
        len: u8,
        /// `true` for a guest write, `false` for a guest read.
        write: bool,
        /// Written bytes (for writes) or zeroed (for reads).
        data: [u8; 8],
    },
    /// Guest x86-64 port I/O (`in`/`out`) with repeat count 1.
    #[cfg(target_arch = "x86_64")]
    Pio {
        /// I/O port number.
        port: u16,
        /// Access width in bytes (`1`, `2`, or `4`).
        size: u8,
        /// `true` for `out`, `false` for `in`.
        write: bool,
        /// Written bytes (for `out`) or zeroed (for `in`).
        data: [u8; 4],
    },
    /// Guest halted (`KVM_EXIT_HLT`).
    Halt,
    /// Guest system event (`KVM_EXIT_SYSTEM_EVENT` or x86-64 `KVM_EXIT_SHUTDOWN` triple fault).
    SystemEvent(SystemEvent),
    /// Run interrupted by a kick or signal (`EINTR` / `EAGAIN` / `KVM_EXIT_INTR`).
    Interrupted,
    /// Per-vCPU dirty ring is full (`KVM_EXIT_DIRTY_RING_FULL`).
    DirtyRingFull,
    /// Hardware VM-entry failure (`KVM_EXIT_FAIL_ENTRY`).
    FailEntry(u64),
    /// KVM internal error (`KVM_EXIT_INTERNAL_ERROR`).
    InternalError(u32),
    /// Guest data abort outside every memory slot with no instruction syndrome
    /// (`KVM_EXIT_ARM_NISV`, `ESR_EL2.ISV == 0`). KVM has not skipped the
    /// faulting instruction: the caller either answers at once with
    /// `Arm64::inject_external_data_abort` or stops the guest.
    #[cfg(target_arch = "aarch64")]
    Nisv {
        /// Valid bits from `ESR_EL2` (`kvm_run.arm_nisv.esr_iss`).
        esr_iss: u64,
        /// Faulting intermediate physical address (`kvm_run.arm_nisv.fault_ipa`).
        fault_ipa: u64,
    },
    /// An exit reason this crate does not decode, carrying `kvm_run.exit_reason`.
    /// The crate cannot answer it: stop the guest rather than `run` it again.
    Unknown(u32),
}

/// Kind of guest system event reported in [`VmExit::SystemEvent`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemEvent {
    /// Guest requested clean power-off (`KVM_EXIT_SYSTEM_EVENT` with
    /// `KVM_SYSTEM_EVENT_SHUTDOWN`, e.g. PSCI `SYSTEM_OFF` on arm64; x86-64
    /// without ACPI produces neither `Shutdown` nor `Reset` today).
    Shutdown,
    /// Guest requested reset (`KVM_EXIT_SYSTEM_EVENT` with
    /// `KVM_SYSTEM_EVENT_RESET`, e.g. PSCI `SYSTEM_RESET` on arm64; x86-64
    /// without ACPI produces neither `Shutdown` nor `Reset` today).
    Reset,
    /// Guest crashed (`KVM_EXIT_SYSTEM_EVENT` with `KVM_SYSTEM_EVENT_CRASH`, or
    /// `KVM_EXIT_SHUTDOWN`, which on x86-64 is a triple fault).
    Crash,
    /// Guest entered suspend (`KVM_EXIT_SYSTEM_EVENT` with
    /// `KVM_SYSTEM_EVENT_SUSPEND`).
    Suspend,
}
