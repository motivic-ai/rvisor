#![forbid(unsafe_code)]

//! Guest mappings of host device descriptors ([`crate::MappingKind::Device`]).
//!
//! A device range is mapped eagerly and whole through `Platform::map` with
//! [`MapSource::Device`](rvisor_kernel_core::MapSource::Device), under the same
//! `AddressSpaceActive` hold that follows its VMA's placement. It has no extents: it is
//! outside copy-on-write, dirty tracking and snapshots, guest faults on it are bus errors,
//! and `fork_cow` does not give it to the child. The warden's own `copy_in` / `copy_out`
//! there are `EFAULT` for now (Linux and gVisor serve them; this needs a warden-side
//! mapping of the descriptor). The per-space [`DeviceRuns`] record what is installed; a
//! run's [`DeviceMapping::hold`] is dropped with zero locks held once its last piece is
//! unmapped from the platform.

use std::sync::Arc;

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_SHARED};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{CacheMode, DeviceRange, GuestRange, Platform, Prot};
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::error::MmError;
use crate::space::MmManager;
use crate::types::MappingFlags;

/// What a device grants one guest `mmap`: the platform maps `device_id` at `offset`
/// (`MAP_SHARED`). `hold` keeps whatever owns the descriptor alive and is dropped only
/// once no part of the mapping is left in the platform. `path` names the device file for
/// listings such as `/proc/<pid>/maps`.
#[derive(Clone)]
pub struct DeviceMapping {
    pub device_id: u32,
    pub offset: u64,
    pub cache_mode: CacheMode,
    pub path: Option<Arc<str>>,
    pub hold: Arc<dyn Send + Sync>,
}

impl core::fmt::Debug for DeviceMapping {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeviceMapping")
            .field("device_id", &self.device_id)
            .field("offset", &self.offset)
            .field("cache_mode", &self.cache_mode)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// One installed device range, as [`MmManager::device_mappings`] lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceRunInfo {
    pub start: u64,
    pub end: u64,
    pub device_id: u32,
    pub offset: u64,
    pub path: Option<Arc<str>>,
}

/// A device mapping on its way into [`MmManager::mmap_placed`].
pub(crate) struct DeviceInstall {
    pub map: DeviceMapping,
    pub flags: MappingFlags,
}

#[derive(Clone, Debug)]
pub(crate) struct DeviceRun {
    pub start: u64,
    pub end: u64,
    pub map: DeviceMapping,
}

impl DeviceRun {
    pub(crate) fn new(start: u64, end: u64, map: DeviceMapping) -> Self {
        Self { start, end, map }
    }

    fn piece(&self, start: u64, end: u64) -> Self {
        let mut map = self.map.clone();
        map.offset += start - self.start;
        Self { start, end, map }
    }

    pub(crate) fn range(&self) -> GuestRange {
        GuestRange::new(self.start, self.end - self.start)
    }

    pub(crate) fn device_range(&self) -> DeviceRange {
        DeviceRange {
            device_id: self.map.device_id,
            offset: self.map.offset,
            len: self.end - self.start,
            cache_mode: self.map.cache_mode,
        }
    }

    fn info(&self) -> DeviceRunInfo {
        DeviceRunInfo {
            start: self.start,
            end: self.end,
            device_id: self.map.device_id,
            offset: self.map.offset,
            path: self.map.path.clone(),
        }
    }
}

/// Sorted, disjoint device runs of one address space.
#[derive(Debug, Default)]
pub(crate) struct DeviceRuns(Vec<DeviceRun>);

impl DeviceRuns {
    pub(crate) fn insert(&mut self, run: DeviceRun) {
        let pos = self.0.partition_point(|r| r.start < run.start);
        debug_assert!(pos == 0 || self.0[pos - 1].end <= run.start);
        debug_assert!(self.0.get(pos).is_none_or(|r| run.end <= r.start));
        self.0.insert(pos, run);
    }

    /// Remove `[start, end)`, keeping the pieces of runs outside it, and return what was removed.
    pub(crate) fn extract(&mut self, start: u64, end: u64) -> Vec<DeviceRun> {
        if !self.0.iter().any(|r| r.start < end && r.end > start) {
            return Vec::new();
        }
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

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<P: Platform> MmManager<P> {
    /// `MAP_SHARED` mapping of a host device: the VMA is placed like an anonymous one
    /// (hint, top-down, `MAP_FIXED` replacing what was there), and `map` is installed in
    /// the platform before the address space can change again. `may_write == false`
    /// refuses `PROT_WRITE` now and in a later `mprotect`; `PROT_EXEC` is always refused
    /// (`PermissionDenied`).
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
        let mut vma_flags = MappingFlags::DEVICE;
        if !may_write {
            vma_flags = vma_flags.union(MappingFlags::NO_MAYWRITE);
        }
        let device = DeviceInstall {
            map,
            flags: vma_flags,
        };
        let flags = flags | MAP_ANONYMOUS;
        self.mmap_placed(thread, as_handle, addr, len, prot, flags, Some(device))
    }

    /// The installed device ranges of `as_handle`, in address order.
    pub fn device_mappings(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<Vec<DeviceRunInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let runs = slot
            .devices
            .try_read()
            .expect("active_lock guarantees reader safety");
        Ok(runs.0.iter().map(DeviceRun::info).collect())
    }

    /// Whether `as_handle` has a device mapping (snapshot and clone refuse such a space).
    pub fn has_device_mappings(&self, as_handle: Handle<AddressSpace>) -> Result<bool, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let runs = slot
            .devices
            .try_read()
            .expect("active_lock guarantees reader safety");
        Ok(!runs.is_empty())
    }
}
