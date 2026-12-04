//! Owned KVM vCPU runner, exclusivity guard, exit decoding, and kick handle.

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use rvisor_kernel_abi::signal::SIGUSR1;
use rvisor_kernel_core::PlatformError;

use super::super::dirty_ring::VcpuDirtyRing;
use super::super::sys::{
    EAGAIN, EINTR, EIO, KVM_EXIT_DIRTY_RING_FULL, KVM_EXIT_FAIL_ENTRY, KVM_EXIT_HLT,
    KVM_EXIT_INTERNAL_ERROR, KVM_EXIT_INTR, KVM_EXIT_MMIO, KVM_EXIT_SHUTDOWN,
    KVM_EXIT_SYSTEM_EVENT, KVM_RUN, KVM_RUN_OFF_FAIL_ENTRY_REASON, KVM_RUN_OFF_INTERNAL_SUBERROR,
    KVM_RUN_OFF_MMIO_DATA, KVM_RUN_OFF_MMIO_IS_WRITE, KVM_RUN_OFF_MMIO_LEN,
    KVM_RUN_OFF_MMIO_PHYS_ADDR, KVM_RUN_OFF_SYSTEM_EVENT_TYPE, KVM_SYSTEM_EVENT_CRASH,
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KVM_SYSTEM_EVENT_SUSPEND,
    errno_to_platform_error, last_errno, syscall,
};
#[cfg(target_arch = "aarch64")]
use super::super::sys::{
    KVM_EXIT_ARM_NISV, KVM_RUN_OFF_ARM_NISV_ESR_ISS, KVM_RUN_OFF_ARM_NISV_FAULT_IPA,
};
#[cfg(target_arch = "x86_64")]
use super::super::sys::{
    KVM_EXIT_IO, KVM_EXIT_IO_IN, KVM_EXIT_IO_OUT, KVM_RUN_MIN_MMAP_SIZE, KVM_RUN_OFF_IO_COUNT,
    KVM_RUN_OFF_IO_DATA_OFFSET, KVM_RUN_OFF_IO_DIRECTION, KVM_RUN_OFF_IO_PORT, KVM_RUN_OFF_IO_SIZE,
};
use super::super::vm::{RamSlots, RunPage};
use super::{SystemEvent, VmExit, exclusive};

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

pub(in crate::kvm) struct VcpuGuard<'a> {
    _guard: exclusive::ExclusiveGuard<'a, VcpuState>,
    fd: RawFd,
    settled: bool,
}

impl VcpuGuard<'_> {
    #[inline]
    pub(in crate::kvm) fn as_raw_fd(&self) -> RawFd {
        self.fd
    }

    #[inline]
    pub(in crate::kvm) fn is_settled(&self) -> bool {
        self.settled
    }

    #[cfg(target_arch = "aarch64")]
    pub(in crate::kvm) fn is_nisv(&mut self) -> bool {
        self._guard.get_mut().nisv
    }

    #[cfg(target_arch = "aarch64")]
    pub(in crate::kvm) fn clear_nisv(&mut self) {
        self._guard.get_mut().nisv = false;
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
    pub(in crate::kvm) fn new(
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

    pub(in crate::kvm) fn lock(&self) -> Result<VcpuGuard<'_>, PlatformError> {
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
    /// [`super::MachineArch::build`] installs the process-wide `SIGUSR1` kick handler;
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
    /// [`super::MachineArch::build`] installs the process-wide `SIGUSR1` kick handler;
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

#[cfg(target_arch = "x86_64")]
pub(super) fn validate_pio_range(
    size: u8,
    data_offset: usize,
    run_size: usize,
) -> Result<(), PlatformError> {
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
