//! Instruction-set-neutral owned KVM system, VM, and `kvm_run` handles.

#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

use core::ffi::{c_char, c_int, c_long};
use core::sync::atomic::AtomicU8;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::PlatformError;

use super::dirty_ring::DIRTY_RING_PREFERRED_BYTES;
use super::guest_ram::{GuestRam, RamMapping};
use super::sys::{
    EACCES, EINVAL, ENODEV, ENOENT, ENOSYS, ENXIO, EPERM, KVM_API_VERSION, KVM_CAP_DIRTY_LOG_RING,
    KVM_CAP_DIRTY_LOG_RING_ACQ_REL, KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP, KVM_CHECK_EXTENSION,
    KVM_CREATE_VCPU, KVM_CREATE_VM, KVM_ENABLE_CAP, KVM_GET_API_VERSION, KVM_GET_DIRTY_LOG,
    KVM_GET_VCPU_MMAP_SIZE, KVM_IOEVENTFD, KVM_IRQFD, KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY,
    KVM_RUN_MIN_MMAP_SIZE, KVM_RUN_OFF_EXIT_REASON, KVM_RUN_OFF_IMMEDIATE_EXIT,
    KVM_SET_USER_MEMORY_REGION, KvmDirtyLog, KvmEnableCap, KvmIoeventfd, KvmIrqfd,
    KvmUserspaceMemoryRegion, MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE,
    errno_to_platform_error, kvm_ioctl, last_errno, mmap, reset_dirty_rings, unmap_ram,
};

const O_RDWR: c_int = crate::sys::O_RDWR as c_int;
const O_CLOEXEC: c_int = crate::sys::O_CLOEXEC as c_int;

unsafe extern "C" {
    fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DirtyTrackingState {
    #[default]
    Off,
    On,
    Failed,
}

impl DirtyTrackingState {
    #[inline]
    pub(super) fn slot_flags(self, read_only: bool) -> u32 {
        let mut flags = if read_only { KVM_MEM_READONLY } else { 0 };
        if self == Self::On && !read_only {
            flags |= KVM_MEM_LOG_DIRTY_PAGES;
        }
        flags
    }
}

pub(super) struct RamSlotEntry {
    pub(super) mapping: Arc<RamMapping>,
    pub(super) guest_addr: u64,
    pub(super) read_only: bool,
}

#[derive(Default)]
pub(super) struct RamSlotsState {
    pub(super) slots: HashMap<u32, RamSlotEntry>,
    pub(super) tracking: DirtyTrackingState,
    pub(super) pending_reset: usize,
    pub(super) dirty_ring_with_bitmap: bool,
}

pub(super) type RamSlots = Arc<Mutex<RamSlotsState>>;

/// The KVM system device (`/dev/kvm`), API version checked.
pub struct Kvm {
    fd: OwnedFd,
}

impl Kvm {
    /// Opens `/dev/kvm` and verifies `KVM_GET_API_VERSION == 12`.
    pub fn open() -> Result<Self, PlatformError> {
        // SAFETY: `c"/dev/kvm"` is a static NUL-terminated path.
        let raw_kvm = unsafe { open(c"/dev/kvm".as_ptr(), O_RDWR | O_CLOEXEC) };
        if raw_kvm < 0 {
            let err = last_errno();
            return Err(match err {
                ENOENT | EACCES | EPERM | ENODEV | ENXIO | ENOSYS => PlatformError::Unsupported,
                other => errno_to_platform_error(other),
            });
        }
        // SAFETY: `open` succeeded and returned a fresh owned fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_kvm) };

        let api_ver = kvm_ioctl(fd.as_raw_fd(), KVM_GET_API_VERSION, 0)
            .map_err(|_| PlatformError::Unsupported)?;
        if api_ver != KVM_API_VERSION {
            return Err(PlatformError::Unsupported);
        }

        Ok(Self { fd })
    }

    pub(super) fn check_extension(&self, cap: c_long) -> c_long {
        kvm_ioctl(self.fd.as_raw_fd(), KVM_CHECK_EXTENSION, cap).unwrap_or(0)
    }

    pub(super) fn vcpu_mmap_size(&self) -> Result<usize, PlatformError> {
        let vcpu_mmap_size = kvm_ioctl(self.fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0)
            .map_err(errno_to_platform_error)?;
        usize::try_from(vcpu_mmap_size)
            .ok()
            .filter(|&n| n >= crate::sys::host_page_size())
            .ok_or(PlatformError::Unsupported)
    }

    pub(super) fn create_vm(&self, vm_type: c_long) -> Result<Vm, PlatformError> {
        let raw_vm =
            kvm_ioctl(self.fd.as_raw_fd(), KVM_CREATE_VM, vm_type).map_err(|err| match err {
                ENOSYS | EPERM | EACCES | ENODEV => PlatformError::Unsupported,
                other => errno_to_platform_error(other),
            })?;
        // SAFETY: `KVM_CREATE_VM` succeeded and returned a fresh owned VM fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_vm as RawFd) };
        Ok(Vm {
            fd,
            ram_slots: Arc::new(Mutex::new(RamSlotsState::default())),
        })
    }

    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// One KVM virtual machine.
pub struct Vm {
    fd: OwnedFd,
    ram_slots: RamSlots,
}

impl Vm {
    /// Maps `ram` into the guest at `guest_addr` as memslot `slot`.
    ///
    /// KVM accepts a second call on a live slot only for the same mapping (a
    /// move or a flags change); a slot cannot be given different backing.
    ///
    /// `slot` must fit in `u16`; the upper 16 bits of KVM's slot field hold an
    /// address-space id, which this interface does not use.
    pub fn set_ram(
        &self,
        slot: u32,
        guest_addr: u64,
        ram: &GuestRam,
        read_only: bool,
    ) -> Result<(), PlatformError> {
        let page_size = crate::sys::host_page_size() as u64;
        let mem_size = ram.len();
        if slot > u16::MAX as u32
            || mem_size == 0
            || !mem_size.is_multiple_of(page_size)
            || !guest_addr.is_multiple_of(page_size)
            || guest_addr.checked_add(mem_size).is_none()
        {
            return Err(PlatformError::InvalidArgument);
        }

        let mut state = self
            .ram_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let flags = state.tracking.slot_flags(read_only);
        let mem = KvmUserspaceMemoryRegion {
            slot,
            flags,
            guest_phys_addr: guest_addr,
            memory_size: mem_size,
            userspace_addr: ram.userspace_addr(),
        };
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_SET_USER_MEMORY_REGION,
            (&raw const mem) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        state.slots.insert(
            slot,
            RamSlotEntry {
                mapping: ram.clone_mapping(),
                guest_addr,
                read_only,
            },
        );
        Ok(())
    }

    /// The kernel raises interrupt `line` each time `trigger` is written.
    ///
    /// Each write is a pulse: the line is raised and lowered at once. Only an
    /// edge-triggered line latches that, so every line given here must be one.
    pub fn irqfd(&self, line: u32, trigger: BorrowedFd<'_>) -> Result<(), PlatformError> {
        let fd = u32::try_from(trigger.as_raw_fd()).map_err(|_| PlatformError::InvalidArgument)?;
        let req = KvmIrqfd {
            fd,
            gsi: line,
            flags: 0,
            resamplefd: 0,
            pad: [0; 16],
        };
        kvm_ioctl(self.fd.as_raw_fd(), KVM_IRQFD, (&raw const req) as c_long)
            .map_err(errno_to_platform_error)?;
        Ok(())
    }

    /// The kernel signals `notify` on every guest write of `len` bytes to
    /// `mmio_addr`, without an exit.
    pub fn ioeventfd(
        &self,
        mmio_addr: u64,
        len: u32,
        notify: BorrowedFd<'_>,
    ) -> Result<(), PlatformError> {
        let req = KvmIoeventfd {
            datamatch: 0,
            addr: mmio_addr,
            len,
            fd: notify.as_raw_fd(),
            flags: 0,
            pad: [0; 36],
        };
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_IOEVENTFD,
            (&raw const req) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub(super) fn check_extension(&self, cap: c_long) -> c_long {
        kvm_ioctl(self.fd.as_raw_fd(), KVM_CHECK_EXTENSION, cap).unwrap_or(0)
    }

    pub(super) fn ram_slots_handle(&self) -> RamSlots {
        Arc::clone(&self.ram_slots)
    }

    pub(super) fn lock_ram_slots(&self) -> std::sync::MutexGuard<'_, RamSlotsState> {
        self.ram_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn contains_ram_range(&self, guest_addr: u64, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let Some(end) = guest_addr.checked_add(len) else {
            return false;
        };
        let state = self.lock_ram_slots();
        state.slots.values().any(|entry| {
            let Some(slot_end) = entry.guest_addr.checked_add(entry.mapping.len()) else {
                return false;
            };
            guest_addr >= entry.guest_addr && end <= slot_end
        })
    }

    pub(super) fn set_slot_dirty_logging(
        &self,
        slot: u32,
        entry: &RamSlotEntry,
        enable: bool,
    ) -> Result<(), PlatformError> {
        let mut flags = if entry.read_only { KVM_MEM_READONLY } else { 0 };
        if enable && !entry.read_only {
            flags |= KVM_MEM_LOG_DIRTY_PAGES;
        }
        let mem = KvmUserspaceMemoryRegion {
            slot,
            flags,
            guest_phys_addr: entry.guest_addr,
            memory_size: entry.mapping.len(),
            userspace_addr: entry.mapping.userspace_addr(),
        };
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_SET_USER_MEMORY_REGION,
            (&raw const mem) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    // The signal mask `reset_dirty_rings` holds does not stop signal-mode task
    // work (an io_uring owned by the calling thread, for one); the caller's
    // count check catches most such early stops, not one after the last entry
    // was counted.
    pub(super) fn reset_dirty_rings(&self) -> Result<usize, PlatformError> {
        reset_dirty_rings(self.fd.as_raw_fd()).map_err(errno_to_platform_error)
    }

    pub(super) fn get_slot_dirty_log(
        &self,
        slot: u32,
        entry: &RamSlotEntry,
        buf: &mut Vec<u64>,
        on_page: &mut dyn FnMut(u64),
    ) -> Result<(), PlatformError> {
        let page_size = crate::sys::host_page_size() as u64;
        let num_pages = usize::try_from(entry.mapping.len() / page_size)
            .map_err(|_| PlatformError::InvalidArgument)?;
        if num_pages == 0 {
            return Ok(());
        }
        let words = num_pages.div_ceil(64);
        buf.clear();
        buf.resize(words, 0);
        // The kernel writes one bit per page of the slot, rounded up to whole
        // 64-bit words: exactly `buf`. The caller holds the slot table lock, so
        // `entry` is the slot KVM has.
        let log = KvmDirtyLog {
            slot,
            padding1: 0,
            dirty_bitmap: buf.as_mut_ptr().cast::<u8>(),
        };
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_GET_DIRTY_LOG,
            (&raw const log) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        decode_dirty_bitmap(num_pages, buf, on_page);
        Ok(())
    }

    /// Enables VM capability `cap` via `KVM_ENABLE_CAP`.
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
    pub(super) fn enable_cap(&self, cap: u32, args: [u64; 4]) -> Result<(), PlatformError> {
        let req = KvmEnableCap {
            cap,
            flags: 0,
            args,
            pad: [0; 64],
        };
        kvm_ioctl(
            self.fd.as_raw_fd(),
            KVM_ENABLE_CAP,
            (&raw const req) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    /// Enables `KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP` so tracked writable slots
    /// keep a backup bitmap alongside the dirty ring and `Machine::take_dirty`
    /// drains it via `KVM_GET_DIRTY_LOG`.
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
    pub(super) fn enable_dirty_ring_with_bitmap(&self) -> Result<(), PlatformError> {
        if self.check_extension(KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP) <= 0 {
            return Err(PlatformError::Unsupported);
        }
        let mut state = self.lock_ram_slots();
        self.enable_cap(KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP as u32, [0; 4])?;
        state.dirty_ring_with_bitmap = true;
        Ok(())
    }

    /// Enable the per-vCPU dirty ring; prefers `KVM_CAP_DIRTY_LOG_RING_ACQ_REL`
    /// over `KVM_CAP_DIRTY_LOG_RING`, returning the ring size in bytes or `None`
    /// if neither capability is supported or accepted.
    pub(super) fn enable_dirty_ring(&self) -> Option<usize> {
        let page_size = crate::sys::host_page_size();
        for cap_id in [KVM_CAP_DIRTY_LOG_RING_ACQ_REL, KVM_CAP_DIRTY_LOG_RING] {
            let max_bytes = self.check_extension(cap_id);
            let Some(ring_bytes) = usize::try_from(max_bytes)
                .ok()
                .filter(|&n| n >= page_size)
                .map(|n| {
                    let capped = n.min(DIRTY_RING_PREFERRED_BYTES);
                    (1usize << capped.ilog2()).max(page_size)
                })
            else {
                continue;
            };
            let cap = KvmEnableCap {
                cap: cap_id as u32,
                flags: 0,
                args: [ring_bytes as u64, 0, 0, 0],
                pad: [0; 64],
            };
            if kvm_ioctl(
                self.fd.as_raw_fd(),
                KVM_ENABLE_CAP,
                (&raw const cap) as c_long,
            )
            .is_ok()
            {
                return Some(ring_bytes);
            }
        }
        None
    }

    pub(super) fn create_vcpu(&self, index: u32) -> Result<OwnedFd, i32> {
        let raw_vcpu = kvm_ioctl(self.fd.as_raw_fd(), KVM_CREATE_VCPU, index as c_long)?;
        // SAFETY: `KVM_CREATE_VCPU` succeeded and returned a fresh owned vCPU fd.
        Ok(unsafe { OwnedFd::from_raw_fd(raw_vcpu as RawFd) })
    }
}

/// Owned mapping of one vCPU's `struct kvm_run`; unmapped on drop.
pub(super) struct RunPage {
    base: usize,
    size: usize,
}

impl Drop for RunPage {
    fn drop(&mut self) {
        unmap_ram(self.base, self.size);
    }
}

impl RunPage {
    pub(super) fn map(vcpu_fd: RawFd, size: usize) -> Result<Self, i32> {
        let page_size = crate::sys::host_page_size();
        if size < KVM_RUN_MIN_MMAP_SIZE || !size.is_multiple_of(page_size) {
            return Err(EINVAL);
        }
        // SAFETY: `size` is a validated non-zero multiple of `host_page_size`
        // covering all `kvm_run` fields read by `RunPage` and `VcpuFd`; `mmap`
        // returns `MAP_FAILED` if `vcpu_fd` is invalid.
        let run_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                vcpu_fd,
                0,
            )
        };
        if run_ptr == MAP_FAILED {
            return Err(last_errno());
        }
        Ok(Self {
            base: run_ptr as usize,
            size,
        })
    }

    #[inline]
    pub(super) fn base(&self) -> usize {
        self.base
    }

    #[inline]
    pub(super) fn size(&self) -> usize {
        self.size
    }

    #[inline]
    pub(super) fn immediate_exit(&self) -> &AtomicU8 {
        // SAFETY: `self` owns the mapped `struct kvm_run` for `&self`'s lifetime,
        // and `self.size >= KVM_RUN_MIN_MMAP_SIZE > KVM_RUN_OFF_IMMEDIATE_EXIT`.
        unsafe { &*((self.base + KVM_RUN_OFF_IMMEDIATE_EXIT) as *const AtomicU8) }
    }

    #[inline]
    pub(super) fn exit_reason(&self) -> u32 {
        // SAFETY: `self.base` holds a valid `struct kvm_run` with
        // `self.size >= KVM_RUN_MIN_MMAP_SIZE >= KVM_RUN_OFF_EXIT_REASON + 4`.
        unsafe { core::ptr::read_volatile((self.base + KVM_RUN_OFF_EXIT_REASON) as *const u32) }
    }
}

fn decode_dirty_bitmap(num_pages: usize, bitmap: &[u64], mut on_page: impl FnMut(u64)) {
    for (word_idx, &word) in bitmap.iter().enumerate() {
        if word == 0 {
            continue;
        }
        let base_page = word_idx * 64;
        if base_page >= num_pages {
            break;
        }
        let limit = (num_pages - base_page).min(64);
        let mut bits = if limit == 64 {
            word
        } else {
            word & ((1u64 << limit) - 1)
        };
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            on_page((base_page + bit) as u64);
            bits &= bits - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_dirty_bitmap_handles_boundaries_and_masks_trailing_bits() {
        let decode = |num_pages: usize, bitmap: &[u64]| {
            let mut pages = Vec::new();
            decode_dirty_bitmap(num_pages, bitmap, |p| pages.push(p));
            pages
        };

        assert_eq!(decode(0, &[u64::MAX]), Vec::<u64>::new());
        assert_eq!(decode(1, &[0]), Vec::<u64>::new());
        assert_eq!(decode(1, &[u64::MAX]), vec![0]);
        assert_eq!(decode(5, &[0b1111_0101]), vec![0, 2, 4]);
        assert_eq!(
            decode(64, &[(1u64 << 0) | (1u64 << 63), u64::MAX]),
            vec![0, 63]
        );
        assert_eq!(decode(65, &[(1u64 << 16), 0b111]), vec![16, 64]);
        assert_eq!(
            decode(130, &[0, (1u64 << 0) | (1u64 << 63), u64::MAX]),
            vec![64, 127, 128, 129]
        );
    }

    #[test]
    fn run_page_map_rejects_invalid_sizes() {
        let page_size = crate::sys::host_page_size();
        for invalid in [
            0,
            1,
            KVM_RUN_MIN_MMAP_SIZE - 1,
            KVM_RUN_MIN_MMAP_SIZE,
            page_size + 1,
        ] {
            assert_eq!(RunPage::map(-1, invalid).err(), Some(EINVAL));
        }
    }

    #[test]
    fn dirty_tracking_state_slot_flags() {
        assert_eq!(DirtyTrackingState::Off.slot_flags(false), 0);
        assert_eq!(DirtyTrackingState::Off.slot_flags(true), KVM_MEM_READONLY);
        assert_eq!(
            DirtyTrackingState::On.slot_flags(false),
            KVM_MEM_LOG_DIRTY_PAGES
        );
        assert_eq!(DirtyTrackingState::On.slot_flags(true), KVM_MEM_READONLY);
        assert_eq!(DirtyTrackingState::Failed.slot_flags(false), 0);
        assert_eq!(
            DirtyTrackingState::Failed.slot_flags(true),
            KVM_MEM_READONLY
        );
    }
}
