#![forbid(unsafe_code)]

//! Guest mappings of host device descriptors ([`MappingKind::Device`]).
//!
//! A device range is mapped eagerly and whole through `Platform::map` with
//! [`MapSource::Device`](rvisor_kernel_core::MapSource::Device). It has no extents: it is
//! outside copy-on-write, dirty tracking, snapshots and guest copies (`copy_in` /
//! `copy_out` and guest faults on it are bus errors), and `fork_cow` does not give it
//! to the child. The per-space [`DeviceRuns`] (guarded by `AddressSpaceActive`) record
//! what is installed; a run's [`DeviceMapping::hold`] is dropped with zero locks held
//! once its last piece is unmapped from the platform.

use std::sync::Arc;

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_SHARED};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{CacheMode, DeviceRange, GuestRange, Platform, Prot};
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::error::MmError;
use crate::space::MmManager;
use crate::types::{MappingFlags, MappingKind, align_up};

/// What a device grants one guest `mmap`: the platform maps `device_id` at `offset`
/// (`MAP_SHARED`). `hold` keeps whatever owns the descriptor alive and is dropped only
/// once no part of the mapping is left in the platform.
#[derive(Clone)]
pub struct DeviceMapping {
    pub device_id: u32,
    pub offset: u64,
    pub cache_mode: CacheMode,
    pub hold: Arc<dyn Send + Sync>,
}

impl core::fmt::Debug for DeviceMapping {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeviceMapping")
            .field("device_id", &self.device_id)
            .field("offset", &self.offset)
            .field("cache_mode", &self.cache_mode)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DeviceRun {
    pub start: u64,
    pub end: u64,
    pub map: DeviceMapping,
}

impl DeviceRun {
    fn piece(&self, start: u64, end: u64) -> Self {
        let mut map = self.map.clone();
        map.offset += start - self.start;
        Self { start, end, map }
    }

    pub(crate) fn range(&self) -> GuestRange {
        GuestRange::new(self.start, self.end - self.start)
    }
}

/// Sorted, disjoint device runs of one address space.
#[derive(Debug, Default)]
pub(crate) struct DeviceRuns(Vec<DeviceRun>);

impl DeviceRuns {
    pub(crate) fn insert(&mut self, run: DeviceRun) {
        let pos = self.0.partition_point(|r| r.start < run.start);
        self.0.insert(pos, run);
    }

    /// Remove `[start, end)`, keeping the pieces of runs outside it, and return what was removed.
    pub(crate) fn extract(&mut self, start: u64, end: u64) -> Vec<DeviceRun> {
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(self.0.len());
        for run in self.0.drain(..) {
            if run.end <= start || run.start >= end {
                kept.push(run);
                continue;
            }
            if run.start < start {
                kept.push(run.piece(run.start, start));
            }
            if run.end > end {
                kept.push(run.piece(end, run.end));
            }
            removed.push(run.piece(run.start.max(start), run.end.min(end)));
        }
        self.0 = kept;
        removed
    }

    /// Installed device ranges inside `[start, end)`, clipped to it.
    pub(crate) fn overlapping(&self, start: u64, end: u64) -> Vec<GuestRange> {
        self.0
            .iter()
            .filter(|r| r.start < end && r.end > start)
            .map(|r| {
                let (s, e) = (r.start.max(start), r.end.min(end));
                GuestRange::new(s, e - s)
            })
            .collect()
    }

    pub(crate) fn drain(&mut self) -> Vec<DeviceRun> {
        core::mem::take(&mut self.0)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

impl<P: Platform> MmManager<P> {
    /// `MAP_SHARED` mapping of a host device: the VMA is placed like an anonymous one
    /// (hint, top-down, `MAP_FIXED` replacing what was there), then `map` is installed
    /// in the platform at once. `may_write == false` refuses `PROT_WRITE` now and in a
    /// later `mprotect`; `PROT_EXEC` is always refused (`PermissionDenied`).
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_device(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        may_write: bool,
        map: DeviceMapping,
    ) -> Result<u64, MmError> {
        if flags & (MAP_SHARED | MAP_ANONYMOUS) != MAP_SHARED {
            return Err(MmError::InvalidArgument);
        }
        if prot.exec() || (prot.write() && !may_write) {
            return Err(MmError::PermissionDenied);
        }
        let len = align_up(len, self.layout.page_size).ok_or(MmError::OutOfMemory)?;
        let extra = if may_write {
            MappingFlags::DEVICE
        } else {
            MappingFlags::DEVICE.union(MappingFlags::NO_MAYWRITE)
        };
        let start = self.mmap_anonymous_kind(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags | MAP_ANONYMOUS,
            MappingKind::Device,
            extra,
        )?;
        if let Err(e) = self.install_device(as_handle, GuestRange::new(start, len), prot, map) {
            let _ = self.munmap(thread, as_handle, start, len);
            return Err(e);
        }
        Ok(start)
    }

    fn install_device(
        &self,
        as_handle: Handle<AddressSpace>,
        at: GuestRange,
        prot: Prot,
        map: DeviceMapping,
    ) -> Result<(), MmError> {
        let slot = self.get_slot(as_handle)?;
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let end = at.start + at.len;
        let ours = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety")
            .lookup(at.start)
            .is_some_and(|v| v.kind == MappingKind::Device && v.start == at.start && v.end == end);
        // Another guest thread unmapped or replaced the range already: nothing to install.
        if !ours {
            return Ok(());
        }
        let active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_r);
        let dev = DeviceRange {
            device_id: map.device_id,
            offset: map.offset,
            len: at.len,
            cache_mode: map.cache_mode,
        };
        self.platform
            .map_device(slot.platform_space, at, dev, prot)?;
        slot.devices
            .try_write()
            .expect("active_lock guarantees exclusivity")
            .insert(DeviceRun {
                start: at.start,
                end,
                map,
            });
        drop(active_w);
        Ok(())
    }

    /// Number of installed device runs in `as_handle` (for tests and leak checks).
    pub fn device_run_count(&self, as_handle: Handle<AddressSpace>) -> Result<usize, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(slot
            .devices
            .try_read()
            .expect("active_lock guarantees reader safety")
            .len())
    }
}
