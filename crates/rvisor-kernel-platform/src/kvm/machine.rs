//! Instruction-set-neutral KVM machine, vCPU runner, and exit types.

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use rvisor_kernel_abi::signal::SIGUSR1;
use rvisor_kernel_core::PlatformError;

use super::dirty_ring::VcpuDirtyRing;
use super::sys::{
    EAGAIN, EINTR, EIO, KVM_EXIT_DIRTY_RING_FULL, KVM_EXIT_FAIL_ENTRY, KVM_EXIT_HLT,
    KVM_EXIT_INTERNAL_ERROR, KVM_EXIT_INTR, KVM_EXIT_MMIO, KVM_EXIT_SHUTDOWN,
    KVM_EXIT_SYSTEM_EVENT, KVM_RUN, KVM_RUN_OFF_FAIL_ENTRY_REASON, KVM_RUN_OFF_INTERNAL_SUBERROR,
    KVM_RUN_OFF_MMIO_DATA, KVM_RUN_OFF_MMIO_IS_WRITE, KVM_RUN_OFF_MMIO_LEN,
    KVM_RUN_OFF_MMIO_PHYS_ADDR, KVM_RUN_OFF_SYSTEM_EVENT_TYPE, KVM_SYSTEM_EVENT_CRASH,
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KVM_SYSTEM_EVENT_SUSPEND,
    errno_to_platform_error, last_errno, syscall,
};
#[cfg(target_arch = "aarch64")]
use super::sys::{KVM_EXIT_ARM_NISV, KVM_RUN_OFF_ARM_NISV_ESR_ISS, KVM_RUN_OFF_ARM_NISV_FAULT_IPA};
#[cfg(target_arch = "x86_64")]
use super::sys::{
    KVM_EXIT_IO, KVM_EXIT_IO_IN, KVM_EXIT_IO_OUT, KVM_RUN_MIN_MMAP_SIZE, KVM_RUN_OFF_IO_COUNT,
    KVM_RUN_OFF_IO_DATA_OFFSET, KVM_RUN_OFF_IO_DIRECTION, KVM_RUN_OFF_IO_PORT, KVM_RUN_OFF_IO_SIZE,
};
use super::vm::{DirtyTrackingState, Kvm, RamSlotEntry, RamSlots, RamSlotsState, RunPage, Vm};

/// One host page of guest RAM written since the previous [`Machine::take_dirty`].
///
/// When the same [`super::guest_ram::GuestRam`] is mapped in more than one
/// memslot, a dirty page is reported under every slot that maps it, whether
/// written by a guest vCPU or through [`super::guest_ram::GuestRam::write`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirtyPage {
    /// The memslot number given to [`Vm::set_ram`].
    pub slot: u32,
    /// Page index within that slot's [`super::guest_ram::GuestRam`], in units of [`dirty_page_bytes()`].
    pub page: u64,
}

/// The size of the page [`DirtyPage`] counts in: the host page size.
#[inline]
pub fn dirty_page_bytes() -> u64 {
    crate::sys::host_page_size() as u64
}

/// A built KVM machine owning its vCPUs, interrupt controller handle,
/// construction configuration, and VM.
pub struct Machine<A: MachineArch + ?Sized> {
    /// Owned vCPU handles built in index order `0..vcpus.len()`.
    pub vcpus: Vec<VcpuFd>,
    /// Architecture-specific interrupt controller handle.
    pub irqchip: A::IrqChip,
    /// What `build` was given. A later change makes `restore` refuse a machine
    /// built from a different configuration.
    pub config: (A::VmConfig, Vec<A::VcpuConfig>),
    /// Owned KVM virtual machine handle. Declared last because struct fields
    /// drop in declaration order, and the vCPUs and interrupt controller must
    /// close before the VM.
    pub vm: Vm,
}

fn reset_dirty_rings_with(
    state: &mut RamSlotsState,
    harvested: usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    state.pending_reset = state.pending_reset.saturating_add(harvested);
    let cleared = reset_rings()?;
    state.pending_reset = state.pending_reset.saturating_sub(cleared);
    if state.pending_reset != 0 {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(())
}

fn cleanup_dirty_tracking_with(
    state: &mut RamSlotsState,
    mut set_slot_logging: impl FnMut(u32, &RamSlotEntry, bool) -> Result<(), PlatformError>,
    mut harvest_rings: impl FnMut() -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    let mut first_err: Option<PlatformError> = None;

    for (&slot, entry) in &state.slots {
        if entry.read_only {
            continue;
        }
        if let Err(err) = set_slot_logging(slot, entry, false) {
            first_err.get_or_insert(err);
        }
    }

    let harvested = harvest_rings();
    if let Err(err) = reset_dirty_rings_with(state, harvested, &mut reset_rings) {
        first_err.get_or_insert(err);
    }

    for entry in state.slots.values() {
        entry.mapping.take_written(|_| {});
    }

    match first_err {
        None => Ok(()),
        Some(err) => Err(err),
    }
}

fn start_dirty_tracking_with(
    state: &mut RamSlotsState,
    mut set_slot_logging: impl FnMut(u32, &RamSlotEntry, bool) -> Result<(), PlatformError>,
    mut harvest_rings: impl FnMut() -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    if state.tracking != DirtyTrackingState::Off {
        return Err(PlatformError::InvalidArgument);
    }

    let mut enabled_any = false;
    for (&slot, entry) in &state.slots {
        if entry.read_only {
            continue;
        }
        if let Err(err) = set_slot_logging(slot, entry, true) {
            if enabled_any {
                state.tracking = match cleanup_dirty_tracking_with(
                    state,
                    &mut set_slot_logging,
                    &mut harvest_rings,
                    &mut reset_rings,
                ) {
                    Ok(()) => DirtyTrackingState::Off,
                    Err(_) => DirtyTrackingState::Failed,
                };
            }
            return Err(err);
        }
        enabled_any = true;
    }

    for entry in state.slots.values() {
        entry.mapping.take_written(|_| {});
    }
    let harvested = harvest_rings();
    if let Err(err) = reset_dirty_rings_with(state, harvested, &mut reset_rings) {
        if enabled_any || state.pending_reset != 0 {
            state.tracking = match cleanup_dirty_tracking_with(
                state,
                &mut set_slot_logging,
                &mut harvest_rings,
                &mut reset_rings,
            ) {
                Ok(()) => DirtyTrackingState::Off,
                Err(_) => DirtyTrackingState::Failed,
            };
        }
        return Err(err);
    }

    state.tracking = DirtyTrackingState::On;
    Ok(())
}

fn stop_dirty_tracking_with(
    state: &mut RamSlotsState,
    mut set_slot_logging: impl FnMut(u32, &RamSlotEntry, bool) -> Result<(), PlatformError>,
    mut harvest_rings: impl FnMut() -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    if state.tracking == DirtyTrackingState::Off {
        return Err(PlatformError::InvalidArgument);
    }

    match cleanup_dirty_tracking_with(
        state,
        &mut set_slot_logging,
        &mut harvest_rings,
        &mut reset_rings,
    ) {
        Ok(()) => {
            state.tracking = DirtyTrackingState::Off;
            Ok(())
        }
        Err(err) => {
            state.tracking = DirtyTrackingState::Failed;
            Err(err)
        }
    }
}

fn sort_and_dedup_tail(out: &mut Vec<DirtyPage>, start_len: usize) {
    if let Some(tail) = out.get_mut(start_len..) {
        tail.sort_unstable();
        let mut unique = 0usize;
        let mut prev: Option<DirtyPage> = None;
        for read in 0..tail.len() {
            if let Some(&page) = tail.get(read)
                && prev != Some(page)
            {
                if unique != read
                    && let Some(dst) = tail.get_mut(unique)
                {
                    *dst = page;
                }
                prev = Some(page);
                unique += 1;
            }
        }
        out.truncate(start_len + unique);
    }
}

fn push_slot_page(
    slot: u32,
    page: u64,
    groups: &[Vec<u32>],
    has_aliases: bool,
    slots: &std::collections::HashMap<u32, RamSlotEntry>,
    out: &mut Vec<DirtyPage>,
) {
    if has_aliases {
        if let Some(group_slots) = groups
            .iter()
            .find(|group_slots| group_slots.contains(&slot))
        {
            for &alias_slot in group_slots {
                out.push(DirtyPage {
                    slot: alias_slot,
                    page,
                });
            }
        }
    } else if slots.contains_key(&slot) {
        out.push(DirtyPage { slot, page });
    }
}

fn take_dirty_with(
    state: &mut RamSlotsState,
    out: &mut Vec<DirtyPage>,
    mut harvest_rings: impl FnMut(&mut dyn FnMut(u32, u64)) -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
    mut get_dirty_log: impl FnMut(u32, &RamSlotEntry, &mut dyn FnMut(u64)) -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    if state.tracking != DirtyTrackingState::On {
        return Err(PlatformError::InvalidArgument);
    }

    let start_len = out.len();
    let mut groups: Vec<Vec<u32>> = Vec::with_capacity(state.slots.len());
    for (&slot, entry) in &state.slots {
        if let Some(group_slots) = groups.iter_mut().find(|group_slots| {
            group_slots
                .first()
                .and_then(|first| state.slots.get(first))
                .is_some_and(|first_entry| Arc::ptr_eq(&first_entry.mapping, &entry.mapping))
        }) {
            group_slots.push(slot);
        } else {
            groups.push(vec![slot]);
        }
    }
    let has_aliases = groups.len() < state.slots.len();

    let harvested = harvest_rings(&mut |slot, page| {
        push_slot_page(slot, page, &groups, has_aliases, &state.slots, out);
    });

    // Reset KVM dirty rings before returning any pages so harvested pages
    // are write-protected again before the caller can read or copy them.
    if let Err(err) = reset_dirty_rings_with(state, harvested, &mut reset_rings) {
        state.tracking = DirtyTrackingState::Failed;
        out.truncate(start_len);
        return Err(err);
    }

    // Drain backup bitmaps after ring reset so `pending_reset` stays exact on
    // error and kernel out-of-vCPU writes are collected last (kvm-api.rst §8.29).
    if state.dirty_ring_with_bitmap {
        for (&slot, entry) in &state.slots {
            if entry.read_only {
                continue;
            }
            if let Err(err) = get_dirty_log(slot, entry, &mut |page| {
                push_slot_page(slot, page, &groups, has_aliases, &state.slots, out);
            }) {
                state.tracking = DirtyTrackingState::Failed;
                out.truncate(start_len);
                return Err(err);
            }
        }
    }

    for group_slots in &groups {
        if let Some(entry) = group_slots.first().and_then(|s| state.slots.get(s)) {
            entry.mapping.take_written(|page| {
                for &slot in group_slots {
                    out.push(DirtyPage { slot, page });
                }
            });
        }
    }

    sort_and_dedup_tail(out, start_len);
    Ok(())
}

impl<A: MachineArch + ?Sized> Machine<A> {
    /// Begins tracking host-page writes to guest RAM by both the guest (via
    /// KVM dirty rings) and the monitor (via [`super::guest_ram::GuestRam`]).
    ///
    /// Allowed only when tracking is off; returns
    /// [`PlatformError::InvalidArgument`] if tracking is already active or in
    /// the failed state. If an error occurs after enabling any slot, tracking
    /// is cleaned up like [`Self::stop_dirty_tracking`]; if that cleanup
    /// fails, tracking enters the failed state while the original error is
    /// returned.
    ///
    /// To recover from the failed state (after an error from
    /// `start_dirty_tracking`, [`Self::take_dirty`], or
    /// [`Self::stop_dirty_tracking`]), call [`Self::stop_dirty_tracking`] until
    /// it succeeds, then call `start_dirty_tracking`, and copy all RAM again.
    pub fn start_dirty_tracking(&self) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        start_dirty_tracking_with(
            &mut state,
            |slot, entry, enable| self.vm.set_slot_dirty_logging(slot, entry, enable),
            || {
                self.vcpus
                    .iter()
                    .map(|vcpu| vcpu.harvest_dirty_ring(|_, _| {}))
                    .sum()
            },
            || self.vm.reset_dirty_rings(),
        )
    }

    /// Stops dirty-page tracking, clearing `KVM_MEM_LOG_DIRTY_PAGES` on all
    /// writable slots and discarding buffered ring entries and written bits.
    ///
    /// Allowed when tracking is active or in the failed state; returns
    /// [`PlatformError::InvalidArgument`] if tracking is off. Tries every
    /// writable slot even after one fails, drains and resets the dirty rings,
    /// and discards device-written bits. Tracking returns to the off state
    /// only if every step succeeds; otherwise it enters or stays in the failed
    /// state and returns the first error.
    ///
    /// After any error from `stop_dirty_tracking` or [`Self::take_dirty`], the
    /// set of pages written since the last successful `take_dirty` is unknown:
    /// call `stop_dirty_tracking` until it succeeds, then
    /// [`Self::start_dirty_tracking`], and copy all RAM again. When
    /// [`VcpuFd::run`] returns [`VmExit::DirtyRingFull`] in the failed state,
    /// `stop_dirty_tracking` is what empties the rings.
    pub fn stop_dirty_tracking(&self) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        stop_dirty_tracking_with(
            &mut state,
            |slot, entry, enable| self.vm.set_slot_dirty_logging(slot, entry, enable),
            || {
                self.vcpus
                    .iter()
                    .map(|vcpu| vcpu.harvest_dirty_ring(|_, _| {}))
                    .sum()
            },
            || self.vm.reset_dirty_rings(),
        )
    }

    /// Appends every host page of guest RAM written since the previous
    /// `take_dirty` (or [`Self::start_dirty_tracking`]) to `out`, sorted and
    /// de-duplicated within the slice appended by this call while leaving any
    /// pre-existing elements in `out` untouched.
    ///
    /// May be called while vCPUs are inside [`VcpuFd::run`]. When `run` returns
    /// [`VmExit::DirtyRingFull`], the monitor calls `take_dirty` and runs the
    /// vCPU again. What `flush_to_guest_ram` writes is reported only by a
    /// `take_dirty` made after it, so the last pass calls this after the flush.
    ///
    /// Returns [`PlatformError::InvalidArgument`] when tracking is off or in
    /// the failed state. If resetting the dirty rings or reading a backup dirty
    /// bitmap fails, `out` is truncated to its length at entry, tracking enters
    /// the failed state, and the error is returned. After any error from
    /// `take_dirty` or [`Self::stop_dirty_tracking`], the set of pages written
    /// since the last successful `take_dirty` is unknown: call
    /// [`Self::stop_dirty_tracking`] until it succeeds (which also empties the
    /// rings if `run` returns [`VmExit::DirtyRingFull`] in the failed state),
    /// then [`Self::start_dirty_tracking`], and copy all RAM again.
    pub fn take_dirty(&self, out: &mut Vec<DirtyPage>) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        let mut bitmap = Vec::new();
        take_dirty_with(
            &mut state,
            out,
            |on_entry| {
                self.vcpus
                    .iter()
                    .map(|vcpu| vcpu.harvest_dirty_ring(&mut *on_entry))
                    .sum()
            },
            || self.vm.reset_dirty_rings(),
            |slot, entry, on_page| {
                self.vm
                    .get_slot_dirty_log(slot, entry, &mut bitmap, on_page)
            },
        )
    }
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
    /// The distinct `MIDR_EL1` and `REVIDR_EL1` values of the host's online cores.
    CoreKinds,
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
            Self::CoreKinds => write!(f, "saved core kinds differ from host"),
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
}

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

#[derive(Clone, Copy)]
enum PendingRead {
    Mmio {
        len: u8,
    },
    #[cfg(target_arch = "x86_64")]
    Pio {
        data_offset: usize,
        size: u8,
    },
}

struct VcpuState {
    pending_read: Option<PendingRead>,
    settled: bool,
    // The last exit was `VmExit::Nisv` and neither `run`, `settle` nor an injection has followed it.
    #[cfg(target_arch = "aarch64")]
    nisv: bool,
}

struct VcpuKickState {
    run_tid: AtomicI32,
    kick_pending: AtomicBool,
    // `run` must precede `_ram_slots`: struct fields drop in declaration order,
    // and the `kvm_run` VMA pins the kernel's VM (and its memslots/irqchip), so
    // `RunPage` must unmap before the host RAM mappings in `_ram_slots` drop.
    run: RunPage,
    _ram_slots: RamSlots,
}

pub(super) struct VcpuGuard<'a> {
    _guard: exclusive::ExclusiveGuard<'a, VcpuState>,
    fd: RawFd,
    settled: bool,
}

impl VcpuGuard<'_> {
    #[inline]
    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd
    }

    #[inline]
    pub(super) fn is_settled(&self) -> bool {
        self.settled
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn take_nisv(&mut self) -> bool {
        core::mem::take(&mut self._guard.get_mut().nisv)
    }
}

/// Owned KVM vCPU descriptor paired with its mapped `struct kvm_run` page
/// and per-vCPU dirty ring.
pub struct VcpuFd {
    fd: OwnedFd,
    index: u32,
    // `dirty_ring` must precede `kick` (which owns `_ram_slots`): struct fields
    // drop in declaration order, and the dirty-ring VMA pins the kernel's VM.
    dirty_ring: VcpuDirtyRing,
    kick: Arc<VcpuKickState>,
    exclusive: exclusive::VcpuExclusive<VcpuState>,
    has_run: AtomicBool,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<VcpuFd>;
    let _ = assert_send_sync::<Kicker>;
};

impl VcpuFd {
    pub(super) fn new(
        fd: OwnedFd,
        index: u32,
        run: RunPage,
        dirty_ring: VcpuDirtyRing,
        ram_slots: RamSlots,
    ) -> Self {
        Self {
            fd,
            index,
            dirty_ring,
            kick: Arc::new(VcpuKickState {
                run_tid: AtomicI32::new(0),
                kick_pending: AtomicBool::new(false),
                run,
                _ram_slots: ram_slots,
            }),
            exclusive: exclusive::VcpuExclusive::new(VcpuState {
                pending_read: None,
                settled: true,
                #[cfg(target_arch = "aarch64")]
                nisv: false,
            }),
            has_run: AtomicBool::new(false),
        }
    }

    pub(super) fn harvest_dirty_ring(&self, on_entry: impl FnMut(u32, u64)) -> usize {
        self.dirty_ring.harvest(on_entry)
    }

    pub(super) fn lock(&self) -> Result<VcpuGuard<'_>, PlatformError> {
        let mut guard = self
            .exclusive
            .try_lock()
            .ok_or(PlatformError::InvalidArgument)?;
        let settled = guard.get_mut().settled;
        Ok(VcpuGuard {
            _guard: guard,
            fd: self.fd.as_raw_fd(),
            settled,
        })
    }

    /// Returns this vCPU's zero-based index.
    #[inline]
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Returns `true` while a thread holds this vCPU inside [`Self::run`].
    ///
    /// A point-in-time read: it does not show that a vCPU is parked. The guard
    /// taken by [`Self::run`] and [`Self::settle`] is what excludes a second user.
    #[inline]
    pub fn is_running(&self) -> bool {
        self.exclusive.is_running()
    }

    /// Returns `true` once [`Self::run`] has issued `KVM_RUN` on this vCPU at
    /// least once, regardless of what it returned.
    #[inline]
    pub fn has_run(&self) -> bool {
        self.has_run.load(Ordering::Acquire)
    }

    /// Enters the guest until the next exit. Fails immediately with
    /// [`PlatformError::InvalidArgument`] if another call already holds this
    /// vCPU or if a read from the previous exit has not been completed.
    ///
    /// [`MachineArch::build`] installs the process-wide `SIGUSR1` kick handler;
    /// threads calling `run` must leave `SIGUSR1` unblocked in their thread
    /// signal mask so [`Kicker::kick`] can interrupt `KVM_RUN`.
    pub fn run(&self) -> Result<VmExit, PlatformError> {
        let mut guard = self
            .exclusive
            .try_lock_for_run()
            .ok_or(PlatformError::InvalidArgument)?;

        if guard.get_mut().pending_read.is_some() {
            return Err(PlatformError::InvalidArgument);
        }
        guard.get_mut().settled = false;
        #[cfg(target_arch = "aarch64")]
        {
            guard.get_mut().nisv = false;
        }

        if self.kick.kick_pending.swap(false, Ordering::SeqCst) {
            self.kick.run.immediate_exit().store(0, Ordering::SeqCst);
            return Ok(VmExit::Interrupted);
        }

        let tid = crate::sys::gettid();
        self.kick.run_tid.store(tid, Ordering::SeqCst);
        self.kick.run.immediate_exit().store(0, Ordering::SeqCst);

        if self.kick.kick_pending.swap(false, Ordering::SeqCst) {
            self.kick.run_tid.store(0, Ordering::SeqCst);
            self.kick.run.immediate_exit().store(0, Ordering::SeqCst);
            return Ok(VmExit::Interrupted);
        }

        self.has_run.store(true, Ordering::Release);

        // SAFETY: `self.fd` is a valid KVM vCPU descriptor and holding `guard`
        // guarantees exclusive execution of `KVM_RUN` on this vCPU.
        let rc = unsafe {
            syscall(
                crate::sys::SYS_IOCTL as c_long,
                self.fd.as_raw_fd() as c_long,
                KVM_RUN,
                0 as c_long,
            )
        };

        if rc < 0 {
            let err = last_errno();
            if err == EINTR || err == EAGAIN {
                self.kick.kick_pending.store(false, Ordering::SeqCst);
                self.kick.run.immediate_exit().store(0, Ordering::SeqCst);
                self.kick.run_tid.store(0, Ordering::SeqCst);
                return Ok(VmExit::Interrupted);
            }
            self.kick.run_tid.store(0, Ordering::SeqCst);
            return Err(errno_to_platform_error(err));
        }

        let exit_reason = self.kick.run.exit_reason();
        if exit_reason == KVM_EXIT_INTR {
            self.kick.kick_pending.store(false, Ordering::SeqCst);
            self.kick.run.immediate_exit().store(0, Ordering::SeqCst);
            self.kick.run_tid.store(0, Ordering::SeqCst);
            return Ok(VmExit::Interrupted);
        }
        self.kick.run_tid.store(0, Ordering::SeqCst);

        self.decode_exit(exit_reason, guard.get_mut())
    }

    /// Brings a vCPU that is out of `run` to an instruction boundary. Call when
    /// the machine is parked, before `flush_to_guest_ram` and the last pass
    /// over dirty RAM.
    /// `Ok(None)`: at a boundary. `Ok(Some(exit))`: finishing the pending
    /// instruction produced a further exit, which the caller handles like any
    /// other and then settles again.
    pub fn settle(&self) -> Result<Option<VmExit>, PlatformError> {
        let mut guard = self
            .exclusive
            .try_lock()
            .ok_or(PlatformError::InvalidArgument)?;

        if guard.get_mut().pending_read.is_some() {
            return Err(PlatformError::InvalidArgument);
        }
        #[cfg(target_arch = "aarch64")]
        {
            guard.get_mut().nisv = false;
        }

        if !self.has_run() || guard.get_mut().settled {
            return Ok(None);
        }

        self.kick.run.immediate_exit().store(1, Ordering::SeqCst);
        // SAFETY: `self.fd` is a valid KVM vCPU descriptor, `immediate_exit` is
        // set to `1`, and holding `guard` guarantees exclusive execution of
        // `KVM_RUN` on this vCPU.
        let rc = unsafe {
            syscall(
                crate::sys::SYS_IOCTL as c_long,
                self.fd.as_raw_fd() as c_long,
                KVM_RUN,
                0 as c_long,
            )
        };
        self.kick.run.immediate_exit().store(0, Ordering::SeqCst);

        if rc < 0 {
            let err = last_errno();
            if err == EINTR {
                guard.get_mut().settled = true;
                return Ok(None);
            }
            return Err(errno_to_platform_error(err));
        }

        let exit_reason = self.kick.run.exit_reason();
        let exit = self.decode_exit(exit_reason, guard.get_mut())?;
        Ok(Some(exit))
    }

    fn decode_exit(
        &self,
        exit_reason: u32,
        state: &mut VcpuState,
    ) -> Result<VmExit, PlatformError> {
        let base = self.kick.run.base();
        match exit_reason {
            KVM_EXIT_INTR => Ok(VmExit::Interrupted),
            KVM_EXIT_MMIO => {
                // SAFETY: `RunPage::map` guarantees `size >= KVM_RUN_MIN_MMAP_SIZE`
                // (`53`), covering `mmio.phys_addr` (32..40), `mmio.data` (40..48),
                // `mmio.len` (48..52), and `mmio.is_write` (52..53). Caller holds
                // `ExclusiveGuard` guaranteeing exclusive access to the `kvm_run`
                // page (apart from the atomic `immediate_exit` byte), so KVM is not
                // concurrently running this vCPU.
                let (addr, raw_len, is_write) = unsafe {
                    (
                        core::ptr::read_volatile((base + KVM_RUN_OFF_MMIO_PHYS_ADDR) as *const u64),
                        core::ptr::read_volatile((base + KVM_RUN_OFF_MMIO_LEN) as *const u32),
                        core::ptr::read_volatile((base + KVM_RUN_OFF_MMIO_IS_WRITE) as *const u8),
                    )
                };
                let len = u8::try_from(raw_len)
                    .ok()
                    .filter(|&n| (1..=8).contains(&n))
                    .ok_or(PlatformError::Backend(EIO))?;
                let write = is_write != 0;
                let mut data = [0u8; 8];
                if write {
                    for (i, slot) in data.iter_mut().take(len as usize).enumerate() {
                        // SAFETY: `KVM_RUN_OFF_MMIO_DATA + i < 48 <= KVM_RUN_MIN_MMAP_SIZE`,
                        // and caller holds `ExclusiveGuard` on this vCPU.
                        *slot = unsafe {
                            core::ptr::read_volatile(
                                (base + KVM_RUN_OFF_MMIO_DATA + i) as *const u8,
                            )
                        };
                    }
                } else {
                    state.pending_read = Some(PendingRead::Mmio { len });
                }
                Ok(VmExit::Mmio {
                    addr,
                    len,
                    write,
                    data,
                })
            }
            #[cfg(target_arch = "x86_64")]
            KVM_EXIT_IO => {
                // SAFETY: `RunPage::map` guarantees `size >= KVM_RUN_MIN_MMAP_SIZE`
                // (`53`), covering `io.direction` (32), `io.size` (33), `io.port` (34..36),
                // `io.count` (36..40), and `io.data_offset` (40..48). Caller holds
                // `ExclusiveGuard` guaranteeing exclusive access to the `kvm_run` page
                // (apart from the atomic `immediate_exit` byte), so KVM is not
                // concurrently running this vCPU.
                let (direction, size, port, count, data_offset) = unsafe {
                    (
                        core::ptr::read_volatile((base + KVM_RUN_OFF_IO_DIRECTION) as *const u8),
                        core::ptr::read_volatile((base + KVM_RUN_OFF_IO_SIZE) as *const u8),
                        core::ptr::read_volatile((base + KVM_RUN_OFF_IO_PORT) as *const u16),
                        core::ptr::read_volatile((base + KVM_RUN_OFF_IO_COUNT) as *const u32),
                        core::ptr::read_volatile((base + KVM_RUN_OFF_IO_DATA_OFFSET) as *const u64),
                    )
                };
                if !matches!(size, 1 | 2 | 4) {
                    return Err(PlatformError::Backend(EIO));
                }
                if count != 1 {
                    return Err(PlatformError::Unsupported);
                }
                let write = match direction {
                    KVM_EXIT_IO_OUT => true,
                    KVM_EXIT_IO_IN => false,
                    _ => return Err(PlatformError::Backend(EIO)),
                };
                let data_off =
                    usize::try_from(data_offset).map_err(|_| PlatformError::Backend(EIO))?;
                validate_pio_range(size, data_off, self.kick.run.size())?;
                let mut data = [0u8; 4];
                if write {
                    for (i, slot) in data.iter_mut().take(size as usize).enumerate() {
                        // SAFETY: `validate_pio_range` checked `KVM_RUN_MIN_MMAP_SIZE <= data_off`
                        // and `data_off + size <= self.kick.run.size()`, staying disjoint from
                        // decoded header fields and `immediate_exit`; caller holds
                        // `ExclusiveGuard` on this vCPU.
                        *slot =
                            unsafe { core::ptr::read_volatile((base + data_off + i) as *const u8) };
                    }
                } else {
                    state.pending_read = Some(PendingRead::Pio {
                        data_offset: data_off,
                        size,
                    });
                }
                Ok(VmExit::Pio {
                    port,
                    size,
                    write,
                    data,
                })
            }
            KVM_EXIT_HLT => Ok(VmExit::Halt),
            KVM_EXIT_SHUTDOWN => Ok(VmExit::SystemEvent(SystemEvent::Crash)),
            KVM_EXIT_SYSTEM_EVENT => {
                // SAFETY: `KVM_RUN_OFF_SYSTEM_EVENT_TYPE + 4 == 36 <= KVM_RUN_MIN_MMAP_SIZE`,
                // and caller holds `ExclusiveGuard` on this vCPU.
                let event_type = unsafe {
                    core::ptr::read_volatile((base + KVM_RUN_OFF_SYSTEM_EVENT_TYPE) as *const u32)
                };
                let ev = match event_type {
                    KVM_SYSTEM_EVENT_SHUTDOWN => SystemEvent::Shutdown,
                    KVM_SYSTEM_EVENT_RESET => SystemEvent::Reset,
                    KVM_SYSTEM_EVENT_CRASH => SystemEvent::Crash,
                    KVM_SYSTEM_EVENT_SUSPEND => SystemEvent::Suspend,
                    _ => return Err(PlatformError::Unsupported),
                };
                Ok(VmExit::SystemEvent(ev))
            }
            KVM_EXIT_DIRTY_RING_FULL => Ok(VmExit::DirtyRingFull),
            KVM_EXIT_FAIL_ENTRY => {
                // SAFETY: `KVM_RUN_OFF_FAIL_ENTRY_REASON + 8 == 40 <= KVM_RUN_MIN_MMAP_SIZE`,
                // and caller holds `ExclusiveGuard` on this vCPU.
                let reason = unsafe {
                    core::ptr::read_volatile((base + KVM_RUN_OFF_FAIL_ENTRY_REASON) as *const u64)
                };
                Ok(VmExit::FailEntry(reason))
            }
            KVM_EXIT_INTERNAL_ERROR => {
                // SAFETY: `KVM_RUN_OFF_INTERNAL_SUBERROR + 4 == 36 <= KVM_RUN_MIN_MMAP_SIZE`,
                // and caller holds `ExclusiveGuard` on this vCPU.
                let suberror = unsafe {
                    core::ptr::read_volatile((base + KVM_RUN_OFF_INTERNAL_SUBERROR) as *const u32)
                };
                Ok(VmExit::InternalError(suberror))
            }
            #[cfg(target_arch = "aarch64")]
            KVM_EXIT_ARM_NISV => {
                // SAFETY: `arm_nisv.esr_iss` (32..40) and `arm_nisv.fault_ipa` (40..48)
                // lie below `KVM_RUN_MIN_MMAP_SIZE`, and caller holds `ExclusiveGuard`
                // on this vCPU.
                let (esr_iss, fault_ipa) = unsafe {
                    (
                        core::ptr::read_volatile(
                            (base + KVM_RUN_OFF_ARM_NISV_ESR_ISS) as *const u64,
                        ),
                        core::ptr::read_volatile(
                            (base + KVM_RUN_OFF_ARM_NISV_FAULT_IPA) as *const u64,
                        ),
                    )
                };
                state.nisv = true;
                Ok(VmExit::Nisv { esr_iss, fault_ipa })
            }
            other => Ok(VmExit::Unknown(other)),
        }
    }

    /// Supplies the bytes for the `VmExit::Mmio` read or `VmExit::Pio` input
    /// that `run` just returned. Must be called before the next `run`;
    /// `data.len()` must equal the access width.
    pub fn complete_read(&self, data: &[u8]) -> Result<(), PlatformError> {
        let mut guard = self
            .exclusive
            .try_lock()
            .ok_or(PlatformError::InvalidArgument)?;
        let pending = guard
            .get_mut()
            .pending_read
            .ok_or(PlatformError::InvalidArgument)?;
        let base = self.kick.run.base();
        match pending {
            PendingRead::Mmio { len } => {
                if data.len() != len as usize || data.len() > 8 {
                    return Err(PlatformError::InvalidArgument);
                }
                for (i, &byte) in data.iter().enumerate() {
                    // SAFETY: `KVM_RUN_OFF_MMIO_DATA + i < 48 <= KVM_RUN_MIN_MMAP_SIZE`,
                    // and holding `guard` guarantees exclusive access to the `kvm_run`
                    // page (apart from the atomic `immediate_exit` byte), so KVM is
                    // not concurrently running this vCPU.
                    unsafe {
                        core::ptr::write_volatile(
                            (base + KVM_RUN_OFF_MMIO_DATA + i) as *mut u8,
                            byte,
                        );
                    }
                }
            }
            #[cfg(target_arch = "x86_64")]
            PendingRead::Pio { data_offset, size } => {
                if data.len() != size as usize {
                    return Err(PlatformError::InvalidArgument);
                }
                validate_pio_range(size, data_offset, self.kick.run.size())?;
                for (i, &byte) in data.iter().enumerate() {
                    // SAFETY: `validate_pio_range` checked `KVM_RUN_MIN_MMAP_SIZE <= data_offset`
                    // and `data_offset + data.len() <= self.kick.run.size()`, staying disjoint
                    // from decoded header fields and `immediate_exit`; holding `guard` guarantees
                    // exclusive access to `kvm_run`.
                    unsafe {
                        core::ptr::write_volatile((base + data_offset + i) as *mut u8, byte);
                    }
                }
            }
        }
        guard.get_mut().pending_read = None;
        Ok(())
    }

    /// Handle that makes a concurrent or future `run` return `VmExit::Interrupted`.
    pub fn kicker(&self) -> Kicker {
        Kicker {
            state: Arc::clone(&self.kick),
        }
    }
}

/// Thread-safe handle that interrupts a concurrent or future [`VcpuFd::run`].
#[derive(Clone)]
pub struct Kicker {
    state: Arc<VcpuKickState>,
}

impl Kicker {
    /// Signals the target vCPU to exit [`VcpuFd::run`] with
    /// [`VmExit::Interrupted`].
    ///
    /// [`MachineArch::build`] installs the process-wide `SIGUSR1` kick handler;
    /// the thread calling [`VcpuFd::run`] must leave `SIGUSR1` unblocked.
    pub fn kick(&self) {
        self.state.kick_pending.store(true, Ordering::SeqCst);
        self.state.run.immediate_exit().store(1, Ordering::SeqCst);
        let tid = self.state.run_tid.load(Ordering::SeqCst);
        if tid > 0 {
            let _ = crate::sys::tgkill(crate::sys::getpid(), tid, SIGUSR1);
        }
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

#[cfg(target_arch = "x86_64")]
fn validate_pio_range(size: u8, data_offset: usize, run_size: usize) -> Result<(), PlatformError> {
    if !matches!(size, 1 | 2 | 4) {
        return Err(PlatformError::Backend(EIO));
    }
    let data_end = data_offset
        .checked_add(size as usize)
        .ok_or(PlatformError::Backend(EIO))?;
    if data_offset < KVM_RUN_MIN_MMAP_SIZE || data_end > run_size {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rvisor_kernel_core::Host;

    use crate::host::{BackingRegistry, LinuxHost};

    use super::super::guest_ram::GuestRam;
    use super::*;

    fn alloc_ram(pages: usize) -> (LinuxHost, rvisor_kernel_core::HostRegion, GuestRam) {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host
            .alloc_backing(pages * crate::sys::host_page_size())
            .expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        (host, region, ram)
    }

    fn insert_slot(
        state: &mut RamSlotsState,
        slot: u32,
        guest_addr: u64,
        ram: &GuestRam,
        ro: bool,
    ) {
        state.slots.insert(
            slot,
            RamSlotEntry {
                mapping: ram.clone_mapping(),
                guest_addr,
                read_only: ro,
            },
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn validate_pio_range_checks_width_and_bounds() {
        let run_size = 4096;
        for width in [1u8, 2, 4] {
            assert_eq!(
                validate_pio_range(width, KVM_RUN_MIN_MMAP_SIZE, run_size),
                Ok(())
            );
            assert_eq!(
                validate_pio_range(width, run_size - width as usize, run_size),
                Ok(())
            );
        }
        for bad_width in [0u8, 3, 5, 8, u8::MAX] {
            assert_eq!(
                validate_pio_range(bad_width, KVM_RUN_MIN_MMAP_SIZE, run_size),
                Err(PlatformError::Backend(EIO))
            );
        }
        assert_eq!(
            validate_pio_range(1, 0, run_size),
            Err(PlatformError::Backend(EIO))
        );
        assert_eq!(
            validate_pio_range(1, KVM_RUN_MIN_MMAP_SIZE - 1, run_size),
            Err(PlatformError::Backend(EIO))
        );
        assert_eq!(
            validate_pio_range(2, run_size - 1, run_size),
            Err(PlatformError::Backend(EIO))
        );
        assert_eq!(
            validate_pio_range(4, usize::MAX, run_size),
            Err(PlatformError::Backend(EIO))
        );
    }

    #[test]
    fn reset_dirty_rings_with_tracks_pending_reset() {
        let mut state = RamSlotsState::default();

        assert_eq!(reset_dirty_rings_with(&mut state, 0, || Ok(0)), Ok(()));
        assert_eq!(state.pending_reset, 0);

        assert_eq!(reset_dirty_rings_with(&mut state, 10, || Ok(10)), Ok(()));
        assert_eq!(state.pending_reset, 0);

        assert_eq!(reset_dirty_rings_with(&mut state, 10, || Ok(12)), Ok(()));
        assert_eq!(state.pending_reset, 0);

        assert_eq!(
            reset_dirty_rings_with(&mut state, 10, || Ok(6)),
            Err(PlatformError::Backend(EIO))
        );
        assert_eq!(state.pending_reset, 4);

        assert_eq!(
            reset_dirty_rings_with(&mut state, 0, || Ok(1)),
            Err(PlatformError::Backend(EIO))
        );
        assert_eq!(state.pending_reset, 3);

        assert_eq!(
            reset_dirty_rings_with(&mut state, 2, || Err(PlatformError::OutOfMemory)),
            Err(PlatformError::OutOfMemory)
        );
        assert_eq!(state.pending_reset, 5);

        assert_eq!(reset_dirty_rings_with(&mut state, 0, || Ok(5)), Ok(()));
        assert_eq!(state.pending_reset, 0);

        state.pending_reset = usize::MAX - 1;
        assert_eq!(
            reset_dirty_rings_with(&mut state, 5, || Err(PlatformError::Backend(EIO))),
            Err(PlatformError::Backend(EIO))
        );
        assert_eq!(state.pending_reset, usize::MAX);
    }

    #[test]
    fn dirty_tracking_start_rollback_leaves_state_off() {
        let (host0, region0, ram0) = alloc_ram(2);
        let (host1, region1, ram1) = alloc_ram(2);
        let (host2, region2, ram2) = alloc_ram(1);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);
        insert_slot(&mut state, 2, 0x20000, &ram2, true);

        let mut first_slot_calls = Vec::new();
        let mut harvest_called = false;
        let mut reset_called = false;
        let err = start_dirty_tracking_with(
            &mut state,
            |slot, _entry, enable| {
                first_slot_calls.push((slot, enable));
                Err(PlatformError::OutOfMemory)
            },
            || {
                harvest_called = true;
                0
            },
            || {
                reset_called = true;
                Ok(0)
            },
        );
        assert_eq!(err, Err(PlatformError::OutOfMemory));
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);
        assert_eq!(first_slot_calls.len(), 1);
        assert!(first_slot_calls[0].1);
        assert!(!harvest_called && !reset_called);

        let mut calls = Vec::new();
        let mut fail_once = true;
        let err = start_dirty_tracking_with(
            &mut state,
            |slot, _entry, enable| {
                calls.push((slot, enable));
                if enable && calls.len() == 2 && fail_once {
                    fail_once = false;
                    return Err(PlatformError::OutOfMemory);
                }
                Ok(())
            },
            || 3,
            || Ok(3),
        );
        assert_eq!(err, Err(PlatformError::OutOfMemory));
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);
        assert_eq!(calls.len(), 4);
        assert!(calls[0].1);
        assert!(calls[1].1);
        let disabled: BTreeSet<u32> = calls.iter().filter(|(_, e)| !*e).map(|(s, _)| *s).collect();
        assert_eq!(disabled, [0, 1].into_iter().collect());

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 2, || Ok(2)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::On);
        assert_eq!(state.pending_reset, 0);
        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(state.pending_reset, 0);

        drop(state);
        drop(ram0);
        drop(ram1);
        drop(ram2);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
        host2.release_region(region2.id).expect("release region2");
    }

    #[test]
    fn dirty_tracking_start_second_slot_and_rollback_disable_fail() {
        let (host0, region0, ram0) = alloc_ram(2);
        let (host1, region1, ram1) = alloc_ram(2);
        let (host2, region2, ram2) = alloc_ram(1);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);
        insert_slot(&mut state, 2, 0x20000, &ram2, true);

        let mut enable_count = 0usize;
        let mut disabled_slots = BTreeSet::new();
        let mut cleanup_reset_called = false;
        let err = start_dirty_tracking_with(
            &mut state,
            |slot, _entry, enable| {
                if enable {
                    enable_count += 1;
                    if enable_count == 2 {
                        return Err(PlatformError::OutOfMemory);
                    }
                    Ok(())
                } else {
                    disabled_slots.insert(slot);
                    if slot == 0 {
                        Err(PlatformError::Backend(EIO))
                    } else {
                        Ok(())
                    }
                }
            },
            || 2,
            || {
                cleanup_reset_called = true;
                Ok(2)
            },
        );
        assert_eq!(err, Err(PlatformError::OutOfMemory));
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 0);
        assert_eq!(disabled_slots, [0, 1].into_iter().collect());
        assert!(cleanup_reset_called);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);

        drop(state);
        drop(ram0);
        drop(ram1);
        drop(ram2);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
        host2.release_region(region2.id).expect("release region2");
    }

    #[test]
    fn dirty_tracking_start_reset_failure_clean_cleanup_ends_off() {
        let (host0, region0, ram0) = alloc_ram(2);
        let (host1, region1, ram1) = alloc_ram(2);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);

        let mut slot_calls = Vec::new();
        let mut harvest_calls = 0usize;
        let mut reset_calls = 0usize;
        let err = start_dirty_tracking_with(
            &mut state,
            |slot, _entry, enable| {
                slot_calls.push((slot, enable));
                Ok(())
            },
            || {
                harvest_calls += 1;
                if harvest_calls == 1 { 7 } else { 2 }
            },
            || {
                reset_calls += 1;
                if reset_calls == 1 {
                    Err(PlatformError::OutOfMemory)
                } else {
                    Ok(9)
                }
            },
        );
        assert_eq!(err, Err(PlatformError::OutOfMemory));
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);
        assert_eq!(harvest_calls, 2);
        assert_eq!(reset_calls, 2);
        let enabled: BTreeSet<u32> = slot_calls
            .iter()
            .filter(|(_, e)| *e)
            .map(|(s, _)| *s)
            .collect();
        let disabled: BTreeSet<u32> = slot_calls
            .iter()
            .filter(|(_, e)| !*e)
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(enabled, [0, 1].into_iter().collect());
        assert_eq!(disabled, enabled);

        drop(state);
        drop(ram0);
        drop(ram1);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
    }

    #[test]
    fn dirty_tracking_start_reset_failure_short_cleanup_ends_failed() {
        let (host0, region0, ram0) = alloc_ram(2);
        let (host1, region1, ram1) = alloc_ram(2);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);

        let mut harvest_calls = 0usize;
        let mut reset_calls = 0usize;
        let err = start_dirty_tracking_with(
            &mut state,
            |_, _, _| Ok(()),
            || {
                harvest_calls += 1;
                if harvest_calls == 1 { 7 } else { 1 }
            },
            || {
                reset_calls += 1;
                if reset_calls == 1 { Ok(3) } else { Ok(2) }
            },
        );
        assert_eq!(err, Err(PlatformError::Backend(EIO)));
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 3);
        assert_eq!(harvest_calls, 2);
        assert_eq!(reset_calls, 2);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(3)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);

        drop(state);
        drop(ram0);
        drop(ram1);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
    }

    #[test]
    fn dirty_tracking_pending_reset_survives_failed_take_until_cleared() {
        let (host, region, ram) = alloc_ram(4);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram, false);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);

        let mut out = Vec::new();
        let err = take_dirty_with(
            &mut state,
            &mut out,
            |on_entry| {
                for p in 0..5 {
                    on_entry(0, p);
                }
                5
            },
            || Ok(2),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        );
        assert_eq!(err, Err(PlatformError::Backend(EIO)));
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 3);
        assert!(out.is_empty());

        let err = stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(2));
        assert_eq!(err, Err(PlatformError::Backend(EIO)));
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 1);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(1)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);

        drop(state);
        drop(ram);
        host.release_region(region.id).expect("release region");
    }

    #[test]
    fn dirty_tracking_take_failure_enters_failed_and_truncates_out() {
        let (host, region, ram) = alloc_ram(4);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram, false);

        let sentinel = DirtyPage { slot: 9, page: 9 };
        let mut out = vec![sentinel];
        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |_| 0,
                || Ok(0),
                |_, _, _| panic!("backup bitmap must not be queried when disabled"),
            ),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(out, vec![sentinel]);
        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Err(PlatformError::InvalidArgument)
        );

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);

        let err = take_dirty_with(
            &mut state,
            &mut out,
            |on_entry| {
                on_entry(0, 1);
                on_entry(0, 2);
                2
            },
            || Err(PlatformError::Backend(EIO)),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        );
        assert_eq!(err, Err(PlatformError::Backend(EIO)));
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 2);
        assert_eq!(out, vec![sentinel]);

        let mut harvest_called = false;
        let mut reset_called = false;
        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |_| {
                    harvest_called = true;
                    0
                },
                || {
                    reset_called = true;
                    Ok(0)
                },
                |_, _, _| panic!("backup bitmap must not be queried when disabled"),
            ),
            Err(PlatformError::InvalidArgument)
        );
        assert!(!harvest_called && !reset_called);
        assert_eq!(out, vec![sentinel]);
        let mut slot_called = false;
        assert_eq!(
            start_dirty_tracking_with(
                &mut state,
                |_, _, _| {
                    slot_called = true;
                    Ok(())
                },
                || {
                    harvest_called = true;
                    0
                },
                || {
                    reset_called = true;
                    Ok(0)
                },
            ),
            Err(PlatformError::InvalidArgument)
        );
        assert!(!slot_called && !harvest_called && !reset_called);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 3, || Ok(5)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::On);
        assert_eq!(state.pending_reset, 0);

        drop(state);
        drop(ram);
        host.release_region(region.id).expect("release region");
    }

    #[test]
    fn dirty_tracking_stop_tries_every_slot_and_stays_failed_until_clean() {
        let (host0, region0, ram0) = alloc_ram(2);
        let (host1, region1, ram1) = alloc_ram(2);
        let (host2, region2, ram2) = alloc_ram(1);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);
        insert_slot(&mut state, 2, 0x20000, &ram2, true);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);

        ram0.write(0, &[0xaa]).expect("ram0.write");

        let mut attempted_slots = BTreeSet::new();
        let mut reset_called = false;
        let err = stop_dirty_tracking_with(
            &mut state,
            |slot, _entry, enable| {
                assert!(!enable);
                attempted_slots.insert(slot);
                if slot == 0 {
                    Err(PlatformError::OutOfMemory)
                } else {
                    Ok(())
                }
            },
            || 5,
            || {
                reset_called = true;
                Err(PlatformError::Backend(EIO))
            },
        );
        assert_eq!(err, Err(PlatformError::OutOfMemory));
        assert_eq!(attempted_slots, [0, 1].into_iter().collect());
        assert!(reset_called);
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 5);

        let mut remaining_device = Vec::new();
        state
            .slots
            .get(&0)
            .unwrap()
            .mapping
            .take_written(|p| remaining_device.push(p));
        assert!(remaining_device.is_empty());

        let mut retry_slots = BTreeSet::new();
        let err = stop_dirty_tracking_with(
            &mut state,
            |slot, _, _| {
                retry_slots.insert(slot);
                Ok(())
            },
            || 2,
            || Err(PlatformError::Backend(EIO)),
        );
        assert_eq!(err, Err(PlatformError::Backend(EIO)));
        assert_eq!(retry_slots, [0, 1].into_iter().collect());
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 7);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(7)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::Off);
        assert_eq!(state.pending_reset, 0);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Err(PlatformError::InvalidArgument)
        );

        drop(state);
        drop(ram0);
        drop(ram1);
        drop(ram2);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
        host2.release_region(region2.id).expect("release region2");
    }

    #[test]
    fn dirty_tracking_take_reports_aliased_slots_for_ring_and_device_writes() {
        let (host, region, ram) = alloc_ram(4);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram, false);
        insert_slot(&mut state, 1, 0x10000, &ram, false);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);
        ram.write(crate::sys::host_page_size() as u64, &[0x42])
            .expect("ram.write page 1");

        let mut out = Vec::new();
        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |on_entry| {
                    on_entry(0, 2);
                    on_entry(1, 3);
                    2
                },
                || Ok(2),
                |_, _, _| panic!("backup bitmap must not be queried when disabled"),
            ),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);
        assert_eq!(
            out,
            vec![
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 2 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 1, page: 1 },
                DirtyPage { slot: 1, page: 2 },
                DirtyPage { slot: 1, page: 3 },
            ]
        );

        drop(state);
        drop(ram);
        host.release_region(region.id).expect("release region");
    }

    #[test]
    fn dirty_tracking_take_sorts_and_dedups_tail_in_place() {
        let (host0, region0, ram0) = alloc_ram(4);
        let (host1, region1, ram1) = alloc_ram(4);
        let mut state = RamSlotsState::default();
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);

        let prefix = vec![
            DirtyPage { slot: 5, page: 9 },
            DirtyPage { slot: 1, page: 2 },
            DirtyPage { slot: 5, page: 9 },
            DirtyPage { slot: 0, page: 1 },
        ];
        let mut out = prefix.clone();

        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |_| 0,
                || Ok(0),
                |_, _, _| panic!("backup bitmap must not be queried when disabled"),
            ),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);
        assert_eq!(out, prefix);

        let page_size = crate::sys::host_page_size() as u64;
        ram0.write(page_size, &[0x11]).expect("ram0.write page 1");
        ram0.write(2 * page_size, &[0x22])
            .expect("ram0.write page 2");

        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |on_entry| {
                    on_entry(0, 3);
                    on_entry(0, 1);
                    on_entry(1, 0);
                    on_entry(0, 3);
                    on_entry(0, 2);
                    5
                },
                || Ok(5),
                |_, _, _| panic!("backup bitmap must not be queried when disabled"),
            ),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);
        assert_eq!(&out[..prefix.len()], prefix.as_slice());
        assert_eq!(
            &out[prefix.len()..],
            &[
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 2 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 1, page: 0 },
            ]
        );

        let after_second = out.clone();
        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |_| 0,
                || Ok(0),
                |_, _, _| panic!("backup bitmap must not be queried when disabled"),
            ),
            Ok(())
        );
        assert_eq!(state.pending_reset, 0);
        assert_eq!(out, after_second);

        drop(state);
        drop(ram0);
        drop(ram1);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
    }

    #[test]
    fn dirty_tracking_take_merges_backup_bitmap_with_ring_and_device_writes() {
        let (host0, region0, ram0) = alloc_ram(4);
        let (host1, region1, ram1) = alloc_ram(4);
        let (host2, region2, ram2) = alloc_ram(2);
        let mut state = RamSlotsState {
            dirty_ring_with_bitmap: true,
            ..RamSlotsState::default()
        };
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);
        insert_slot(&mut state, 2, 0x20000, &ram2, true);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );

        let page_size = crate::sys::host_page_size() as u64;
        ram0.write(page_size, &[0x11]).expect("ram0.write page 1");

        let prefix = vec![DirtyPage { slot: 9, page: 9 }];
        let mut out = prefix.clone();
        let mut queried_slots = BTreeSet::new();
        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |on_entry| {
                    on_entry(0, 2);
                    1
                },
                || Ok(1),
                |slot, entry, on_page| {
                    assert!(!entry.read_only);
                    queried_slots.insert(slot);
                    match slot {
                        0 => {
                            on_page(2);
                            on_page(3);
                        }
                        1 => {
                            on_page(0);
                        }
                        other => panic!("unexpected slot {other}"),
                    }
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(queried_slots, [0, 1].into_iter().collect());
        assert_eq!(&out[..prefix.len()], prefix.as_slice());
        assert_eq!(
            &out[prefix.len()..],
            &[
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 2 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 1, page: 0 },
            ]
        );

        drop(state);
        drop(ram0);
        drop(ram1);
        drop(ram2);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
        host2.release_region(region2.id).expect("release region2");
    }

    #[test]
    fn dirty_tracking_take_reports_aliased_slots_for_backup_bitmap() {
        let (host, region, ram) = alloc_ram(4);
        let mut state = RamSlotsState {
            dirty_ring_with_bitmap: true,
            ..RamSlotsState::default()
        };
        insert_slot(&mut state, 0, 0x0, &ram, false);
        insert_slot(&mut state, 1, 0x10000, &ram, false);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );

        let mut out = Vec::new();
        assert_eq!(
            take_dirty_with(
                &mut state,
                &mut out,
                |_| 0,
                || Ok(0),
                |slot, _, on_page| {
                    if slot == 0 {
                        on_page(2);
                    }
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(
            out,
            vec![
                DirtyPage { slot: 0, page: 2 },
                DirtyPage { slot: 1, page: 2 },
            ]
        );

        drop(state);
        drop(ram);
        host.release_region(region.id).expect("release region");
    }

    #[test]
    fn dirty_tracking_take_backup_bitmap_failure_enters_failed_and_truncates_out() {
        let (host0, region0, ram0) = alloc_ram(4);
        let (host1, region1, ram1) = alloc_ram(4);
        let mut state = RamSlotsState {
            dirty_ring_with_bitmap: true,
            ..RamSlotsState::default()
        };
        insert_slot(&mut state, 0, 0x0, &ram0, false);
        insert_slot(&mut state, 1, 0x10000, &ram1, false);

        assert_eq!(
            start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );

        let sentinel = DirtyPage { slot: 7, page: 7 };
        let mut out = vec![sentinel];
        let mut calls = 0usize;
        let err = take_dirty_with(
            &mut state,
            &mut out,
            |on_entry| {
                on_entry(0, 1);
                1
            },
            || Ok(1),
            |_, _, on_page| {
                calls += 1;
                if calls == 1 {
                    on_page(2);
                    Ok(())
                } else {
                    Err(PlatformError::Backend(EIO))
                }
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(err, Err(PlatformError::Backend(EIO)));
        assert_eq!(state.tracking, DirtyTrackingState::Failed);
        assert_eq!(state.pending_reset, 0);
        assert_eq!(out, vec![sentinel]);

        assert_eq!(
            stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
            Ok(())
        );
        assert_eq!(state.tracking, DirtyTrackingState::Off);

        drop(state);
        drop(ram0);
        drop(ram1);
        host0.release_region(region0.id).expect("release region0");
        host1.release_region(region1.id).expect("release region1");
    }
}
