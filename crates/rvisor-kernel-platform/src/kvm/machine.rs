//! Instruction-set-neutral KVM machine, vCPU runner, and exit types.

#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use rvisor_kernel_abi::signal::SIGUSR1;
use rvisor_kernel_core::PlatformError;

use super::dirty_ring::VcpuDirtyRing;
use super::guest_ram::RamMapping;
use super::sys::{
    EAGAIN, EINTR, EIO, KVM_EXIT_DIRTY_RING_FULL, KVM_EXIT_FAIL_ENTRY, KVM_EXIT_HLT,
    KVM_EXIT_INTERNAL_ERROR, KVM_EXIT_INTR, KVM_EXIT_MMIO, KVM_EXIT_SHUTDOWN,
    KVM_EXIT_SYSTEM_EVENT, KVM_RUN, KVM_RUN_OFF_FAIL_ENTRY_REASON, KVM_RUN_OFF_INTERNAL_SUBERROR,
    KVM_RUN_OFF_MMIO_DATA, KVM_RUN_OFF_MMIO_IS_WRITE, KVM_RUN_OFF_MMIO_LEN,
    KVM_RUN_OFF_MMIO_PHYS_ADDR, KVM_RUN_OFF_SYSTEM_EVENT_TYPE, KVM_SYSTEM_EVENT_CRASH,
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KVM_SYSTEM_EVENT_SUSPEND,
    errno_to_platform_error, last_errno, syscall,
};
#[cfg(target_arch = "x86_64")]
use super::sys::{
    KVM_EXIT_IO, KVM_EXIT_IO_IN, KVM_EXIT_IO_OUT, KVM_RUN_MIN_MMAP_SIZE, KVM_RUN_OFF_IO_COUNT,
    KVM_RUN_OFF_IO_DATA_OFFSET, KVM_RUN_OFF_IO_DIRECTION, KVM_RUN_OFF_IO_PORT, KVM_RUN_OFF_IO_SIZE,
};
use super::vm::{Kvm, RamSlots, RunPage, Vm};

/// One host page of guest RAM written since the previous [`Machine::take_dirty`].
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

impl<A: MachineArch + ?Sized> Machine<A> {
    /// Begins tracking host-page writes to guest RAM by both the guest (via
    /// KVM dirty rings) and the monitor (via [`super::guest_ram::GuestRam`]).
    ///
    /// Returns [`PlatformError::InvalidArgument`] if tracking is already active.
    pub fn start_dirty_tracking(&self) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        if state.tracking {
            return Err(PlatformError::InvalidArgument);
        }

        let mut updated_slots = Vec::new();
        for (&slot, entry) in &state.slots {
            if entry.read_only {
                continue;
            }
            if let Err(err) = self.vm.set_slot_dirty_logging(slot, entry, true) {
                for prev_slot in updated_slots {
                    if let Some(prev_entry) = state.slots.get(&prev_slot) {
                        let _ = self.vm.set_slot_dirty_logging(prev_slot, prev_entry, false);
                    }
                }
                return Err(err);
            }
            updated_slots.push(slot);
        }

        for entry in state.slots.values() {
            entry.mapping.take_written(|_| {});
        }
        for vcpu in &self.vcpus {
            vcpu.harvest_dirty_ring(|_, _| {});
        }
        if let Err(err) = self.vm.reset_dirty_rings() {
            for prev_slot in updated_slots {
                if let Some(prev_entry) = state.slots.get(&prev_slot) {
                    let _ = self.vm.set_slot_dirty_logging(prev_slot, prev_entry, false);
                }
            }
            return Err(err);
        }

        state.tracking = true;
        Ok(())
    }

    /// Stops dirty-page tracking, clearing `KVM_MEM_LOG_DIRTY_PAGES` on all
    /// writable slots and discarding buffered ring entries and written bits.
    ///
    /// Returns [`PlatformError::InvalidArgument`] if tracking is not active.
    pub fn stop_dirty_tracking(&self) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        if !state.tracking {
            return Err(PlatformError::InvalidArgument);
        }

        for (&slot, entry) in &state.slots {
            if entry.read_only {
                continue;
            }
            self.vm.set_slot_dirty_logging(slot, entry, false)?;
        }

        for vcpu in &self.vcpus {
            vcpu.harvest_dirty_ring(|_, _| {});
        }
        self.vm.reset_dirty_rings()?;

        for entry in state.slots.values() {
            entry.mapping.take_written(|_| {});
        }

        state.tracking = false;
        Ok(())
    }

    /// Appends every host page of guest RAM written since the previous
    /// `take_dirty` (or [`Self::start_dirty_tracking`]) to `out`, sorted and
    /// de-duplicated within the slice appended by this call while leaving any
    /// pre-existing elements in `out` untouched.
    ///
    /// May be called while vCPUs are inside [`VcpuFd::run`]. When `run` returns
    /// [`VmExit::DirtyRingFull`], the monitor calls `take_dirty` and runs the
    /// vCPU again.
    ///
    /// Returns [`PlatformError::InvalidArgument`] if tracking is not active.
    pub fn take_dirty(&self, out: &mut Vec<DirtyPage>) -> Result<(), PlatformError> {
        let state = self.vm.lock_ram_slots();
        if !state.tracking {
            return Err(PlatformError::InvalidArgument);
        }

        let start_len = out.len();

        for vcpu in &self.vcpus {
            vcpu.harvest_dirty_ring(|slot, page| {
                if state.slots.contains_key(&slot) {
                    out.push(DirtyPage { slot, page });
                }
            });
        }

        // Reset KVM dirty rings before returning any pages so harvested pages
        // are write-protected again before the caller can read or copy them.
        if let Err(err) = self.vm.reset_dirty_rings() {
            out.truncate(start_len);
            return Err(err);
        }

        let mut groups: Vec<(&Arc<RamMapping>, Vec<u32>)> = Vec::with_capacity(state.slots.len());
        for (&slot, entry) in &state.slots {
            if let Some((_, slots)) = groups
                .iter_mut()
                .find(|(mapping, _)| Arc::ptr_eq(mapping, &entry.mapping))
            {
                slots.push(slot);
            } else {
                groups.push((&entry.mapping, vec![slot]));
            }
        }
        for (mapping, slots) in groups {
            mapping.take_written(|page| {
                for &slot in &slots {
                    out.push(DirtyPage { slot, page });
                }
            });
        }

        let mut appended = out.split_off(start_len);
        appended.sort_unstable();
        appended.dedup();
        out.append(&mut appended);
        Ok(())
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
    fn restore(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError>;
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
            _ => Err(PlatformError::Unsupported),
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

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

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
}
