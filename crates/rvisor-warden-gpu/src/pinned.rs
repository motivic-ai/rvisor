//! Driver-pinned guest extent tracker.
//!
//! Passthrough device drivers perform DMA directly against pinned host pages,
//! bypassing guest CPU page tables and dirty logs. This module enforces the
//! pinned-extent safety invariants:
//!
//! 1. **Never shared while pinned**: Sharing is broken before a pin is
//!    forwarded to the driver.
//! 2. **Eager copy on guest fork**: Forking a guest address space copies every
//!    pinned extent eagerly for the child rather than marking the parent's
//!    extent copy-on-write, preventing the parent's next write from relocating
//!    away from the pages held by the device.
//! 3. **Copy during stop-the-world pause**: While the device is quiesced during
//!    snapshot or move, pinned extents are copied explicitly so DMA writes are
//!    never missed and never land in frozen snapshot extents.
//! 4. **Zero leaks on FD close**: Host descriptor close asserts that every
//!    extent pinned through that descriptor has been unpinned cleanly.

use std::collections::BTreeMap;
use std::fmt;

use rvisor_kernel_core::{ExtentRun, GuestRange};

use crate::passthrough::BrokerFdId;

/// Standard 4 KiB extent granularity for page alignment checks.
pub const PINNED_PAGE_SIZE: u64 = 4096;

/// Monotonic identifier for a driver-pinned guest extent.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct PinId(pub u64);

/// Identifier for a guest address space (one per guest process).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct AddressSpaceId(pub u64);

/// Metadata for one guest VA range and backing extent pinned by a host driver.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PinnedExtent {
    pub id: PinId,
    pub owner_fd: BrokerFdId,
    pub address_space: AddressSpaceId,
    pub guest_range: GuestRange,
    pub extent: ExtentRun,
    /// Optional NVIDIA RM `(client, object)` handle that owns this pin.
    pub rm_owner: Option<(u32, u32)>,
}

/// Record describing a pinned extent eagerly copied into a forked child.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ForkCopiedExtent {
    pub pin_id: PinId,
    pub parent_space: AddressSpaceId,
    pub child_space: AddressSpaceId,
    pub guest_range: GuestRange,
    pub parent_extent: ExtentRun,
    pub child_extent: ExtentRun,
}

/// Snapshot of a pinned extent captured during a quiesced stop-the-world pause.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedSnapshotRecord {
    pub pin_id: PinId,
    pub owner_fd: BrokerFdId,
    pub address_space: AddressSpaceId,
    pub guest_range: GuestRange,
    pub extent: ExtentRun,
    /// Exact bytes captured from the pinned backing while the device was quiesced.
    pub bytes: Vec<u8>,
}

/// Errors returned by [`PinnedExtentTracker`] and [`ExtentMemoryOps`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PinnedError {
    /// Range is empty, unaligned, overflows, or disagrees with extent length.
    InvalidRange {
        guest_range: GuestRange,
        extent_len: u64,
    },
    /// Range overlaps an already-pinned range in the same address space.
    OverlappingPin {
        guest_range: GuestRange,
        existing_pin: PinId,
    },
    /// Attempted to fork an address space onto itself.
    InvalidForkSpaces(AddressSpaceId),
    /// Backing failed to break sharing before pinning.
    SharingNotBroken(ExtentRun),
    /// Fork produced a child extent that still aliases the parent's pinned extent.
    ForkAliasedPinnedExtent {
        pin_id: PinId,
        parent_extent: ExtentRun,
        child_extent: ExtentRun,
    },
    /// Attempted to snapshot pinned extents while the device was not quiesced.
    DeviceNotQuiesced,
    /// Unknown pin identifier.
    UnknownPin(PinId),
    /// Attempted to close a host device FD while pinned extents remain attached.
    LeakedPinsOnClose { fd: BrokerFdId, pin_ids: Vec<PinId> },
    /// Memory backing operation failed.
    BackingError(String),
}

impl fmt::Display for PinnedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRange {
                guest_range,
                extent_len,
            } => write!(
                f,
                "invalid pinned range [0x{:x}, +0x{:x}) with extent len 0x{extent_len:x}",
                guest_range.start, guest_range.len
            ),
            Self::OverlappingPin {
                guest_range,
                existing_pin,
            } => write!(
                f,
                "pinned range [0x{:x}, +0x{:x}) overlaps existing pin {}",
                guest_range.start, guest_range.len, existing_pin.0
            ),
            Self::InvalidForkSpaces(space) => {
                write!(f, "cannot fork address space {} onto itself", space.0)
            }
            Self::SharingNotBroken(ext) => {
                write!(f, "extent {:?} remained shared after break_sharing", ext)
            }
            Self::ForkAliasedPinnedExtent {
                pin_id,
                parent_extent,
                child_extent,
            } => write!(
                f,
                "fork aliased pinned extent {} (parent {:?}, child {:?})",
                pin_id.0, parent_extent, child_extent
            ),
            Self::DeviceNotQuiesced => {
                write!(f, "cannot copy pinned extents while device is not quiesced")
            }
            Self::UnknownPin(id) => write!(f, "unknown pin id {}", id.0),
            Self::LeakedPinsOnClose { fd, pin_ids } => write!(
                f,
                "broker fd {} still holds {} pinned extent(s) before close: {:?}",
                fd.0,
                pin_ids.len(),
                pin_ids
            ),
            Self::BackingError(msg) => write!(f, "extent backing error: {msg}"),
        }
    }
}

impl std::error::Error for PinnedError {}

/// Memory-management callbacks used by [`PinnedExtentTracker`] to break sharing,
/// eagerly duplicate extents at fork, and capture pinned bytes during pause.
pub trait ExtentMemoryOps {
    /// Returns `true` if `extent` is currently copy-on-write shared with another mapping.
    fn is_extent_shared(&self, extent: ExtentRun) -> bool;

    /// Break sharing on `extent` mapped at `guest_range` in `space`, returning
    /// an exclusive [`ExtentRun`] safe to pin for device DMA.
    fn break_sharing(
        &mut self,
        space: AddressSpaceId,
        guest_range: GuestRange,
        extent: ExtentRun,
    ) -> Result<ExtentRun, PinnedError>;

    /// Read the exact raw bytes currently residing in `extent`.
    fn read_extent(&self, extent: ExtentRun, out: &mut [u8]) -> Result<(), PinnedError>;

    /// Allocate a brand-new, non-shared extent for `child_space` at `guest_range`
    /// initialized with `bytes` (used by eager copy on guest fork).
    fn alloc_private_extent_copy(
        &mut self,
        child_space: AddressSpaceId,
        guest_range: GuestRange,
        bytes: &[u8],
    ) -> Result<ExtentRun, PinnedError>;
}

/// Tracks every guest virtual address range and [`ExtentRun`] pinned by a
/// passthrough host device driver.
#[derive(Debug, Default)]
pub struct PinnedExtentTracker {
    next_pin_id: u64,
    pins: BTreeMap<PinId, PinnedExtent>,
}

fn ranges_overlap(a: GuestRange, b: GuestRange) -> bool {
    let (Some(a_end), Some(b_end)) = (a.end(), b.end()) else {
        return false;
    };
    a.len > 0 && b.len > 0 && a.start < b_end && b.start < a_end
}

fn extents_overlap(a: ExtentRun, b: ExtentRun) -> bool {
    if a.region != b.region || a.len == 0 || b.len == 0 {
        return false;
    }
    let (Some(a_end), Some(b_end)) = (a.offset.checked_add(a.len), b.offset.checked_add(b.len))
    else {
        return true;
    };
    a.offset < b_end && b.offset < a_end
}

impl PinnedExtentTracker {
    pub fn new() -> Self {
        Self {
            next_pin_id: 1,
            pins: BTreeMap::new(),
        }
    }

    /// Pin `guest_range` backed by `extent` on behalf of `owner_fd`.
    ///
    /// Breaks copy-on-write sharing BEFORE recording the pin so the driver
    /// always receives exclusive host frames, and rejects overlapping pins in
    /// the same address space.
    pub fn pin_range(
        &mut self,
        owner_fd: BrokerFdId,
        address_space: AddressSpaceId,
        guest_range: GuestRange,
        extent: ExtentRun,
        rm_owner: Option<(u32, u32)>,
        backing: &mut dyn ExtentMemoryOps,
    ) -> Result<PinnedExtent, PinnedError> {
        if guest_range.len == 0
            || guest_range.end().is_none()
            || !guest_range.is_page_aligned(PINNED_PAGE_SIZE)
            || extent.len != guest_range.len
            || extent.offset.checked_add(extent.len).is_none()
        {
            return Err(PinnedError::InvalidRange {
                guest_range,
                extent_len: extent.len,
            });
        }

        if let Some(existing) = self.pins_overlapping(address_space, guest_range).first() {
            return Err(PinnedError::OverlappingPin {
                guest_range,
                existing_pin: existing.id,
            });
        }

        // Invariant 1: break sharing BEFORE forwarding the pin to the driver.
        let exclusive_extent = if backing.is_extent_shared(extent) {
            backing.break_sharing(address_space, guest_range, extent)?
        } else {
            extent
        };
        if exclusive_extent.len != guest_range.len
            || exclusive_extent
                .offset
                .checked_add(exclusive_extent.len)
                .is_none()
        {
            return Err(PinnedError::InvalidRange {
                guest_range,
                extent_len: exclusive_extent.len,
            });
        }
        if backing.is_extent_shared(exclusive_extent) {
            return Err(PinnedError::SharingNotBroken(exclusive_extent));
        }

        let id = PinId(self.next_pin_id);
        self.next_pin_id += 1;
        let entry = PinnedExtent {
            id,
            owner_fd,
            address_space,
            guest_range,
            extent: exclusive_extent,
            rm_owner,
        };
        self.pins.insert(id, entry);
        Ok(entry)
    }

    /// Unpin a previously pinned extent by [`PinId`].
    pub fn unpin(&mut self, id: PinId) -> Result<PinnedExtent, PinnedError> {
        self.pins.remove(&id).ok_or(PinnedError::UnknownPin(id))
    }

    /// Unpin all extents owned by `fd`, returning the released records.
    pub fn unpin_all_for_fd(&mut self, fd: BrokerFdId) -> Vec<PinnedExtent> {
        let ids: Vec<PinId> = self
            .pins
            .values()
            .filter(|p| p.owner_fd == fd)
            .map(|p| p.id)
            .collect();
        let mut released = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = self.pins.remove(&id) {
                released.push(entry);
            }
        }
        released
    }

    /// Assert that `fd` holds zero remaining pinned extents prior to closing it.
    pub fn assert_unpinned_before_close(&self, fd: BrokerFdId) -> Result<(), PinnedError> {
        let leaked: Vec<PinId> = self
            .pins
            .values()
            .filter(|p| p.owner_fd == fd)
            .map(|p| p.id)
            .collect();
        if !leaked.is_empty() {
            return Err(PinnedError::LeakedPinsOnClose {
                fd,
                pin_ids: leaked,
            });
        }
        Ok(())
    }

    /// Enforce the pinned-extent fork invariant when `parent_space` forks `child_space`:
    /// every pinned extent in `parent_space` is eagerly copied into a brand-new
    /// private extent for `child_space` and NEVER CoW-shared with the parent.
    ///
    /// The parent keeps its original exclusive backing pages so the driver's
    /// DMA target stays identical across subsequent parent writes.
    pub fn on_guest_fork(
        &self,
        parent_space: AddressSpaceId,
        child_space: AddressSpaceId,
        backing: &mut dyn ExtentMemoryOps,
    ) -> Result<Vec<ForkCopiedExtent>, PinnedError> {
        if parent_space == child_space {
            return Err(PinnedError::InvalidForkSpaces(parent_space));
        }

        let parent_pins = self.pinned_ranges_for_space(parent_space);
        let mut copied = Vec::with_capacity(parent_pins.len());

        for pin in parent_pins {
            let len = usize::try_from(pin.extent.len).map_err(|_| PinnedError::InvalidRange {
                guest_range: pin.guest_range,
                extent_len: pin.extent.len,
            })?;
            let mut buf = vec![0u8; len];
            backing.read_extent(pin.extent, &mut buf)?;
            let child_extent =
                backing.alloc_private_extent_copy(child_space, pin.guest_range, &buf)?;

            if child_extent.len != pin.guest_range.len
                || child_extent.offset.checked_add(child_extent.len).is_none()
            {
                return Err(PinnedError::InvalidRange {
                    guest_range: pin.guest_range,
                    extent_len: child_extent.len,
                });
            }

            // Verify neither extent is shared and their backing byte intervals do not overlap.
            if extents_overlap(child_extent, pin.extent)
                || backing.is_extent_shared(pin.extent)
                || backing.is_extent_shared(child_extent)
            {
                return Err(PinnedError::ForkAliasedPinnedExtent {
                    pin_id: pin.id,
                    parent_extent: pin.extent,
                    child_extent,
                });
            }

            copied.push(ForkCopiedExtent {
                pin_id: pin.id,
                parent_space,
                child_space,
                guest_range: pin.guest_range,
                parent_extent: pin.extent,
                child_extent,
            });
        }

        Ok(copied)
    }

    /// Snapshot every currently pinned extent during a quiesced stop-the-world pause.
    ///
    /// Refuses to run if `device_quiesced` is `false`.
    pub fn copy_pinned_during_pause(
        &self,
        device_quiesced: bool,
        backing: &dyn ExtentMemoryOps,
    ) -> Result<Vec<PinnedSnapshotRecord>, PinnedError> {
        if !device_quiesced {
            return Err(PinnedError::DeviceNotQuiesced);
        }

        let mut snapshots = Vec::with_capacity(self.pins.len());
        for pin in self.pins.values() {
            let len = usize::try_from(pin.extent.len).map_err(|_| PinnedError::InvalidRange {
                guest_range: pin.guest_range,
                extent_len: pin.extent.len,
            })?;
            let mut bytes = vec![0u8; len];
            backing.read_extent(pin.extent, &mut bytes)?;
            snapshots.push(PinnedSnapshotRecord {
                pin_id: pin.id,
                owner_fd: pin.owner_fd,
                address_space: pin.address_space,
                guest_range: pin.guest_range,
                extent: pin.extent,
                bytes,
            });
        }
        Ok(snapshots)
    }

    /// List all pinned extents belonging to `space`.
    pub fn pinned_ranges_for_space(&self, space: AddressSpaceId) -> Vec<PinnedExtent> {
        self.pins
            .values()
            .filter(|p| p.address_space == space)
            .copied()
            .collect()
    }

    /// Look up a single pin by ID.
    pub fn get(&self, id: PinId) -> Option<PinnedExtent> {
        self.pins.get(&id).copied()
    }

    /// List all pinned extents in `space` overlapping `range`.
    pub fn pins_overlapping(&self, space: AddressSpaceId, range: GuestRange) -> Vec<PinnedExtent> {
        self.pins
            .values()
            .filter(|p| p.address_space == space && ranges_overlap(p.guest_range, range))
            .copied()
            .collect()
    }

    /// Returns `true` if `addr` in `space` lies inside any pinned guest range.
    pub fn is_pinned_va(&self, space: AddressSpaceId, addr: u64) -> bool {
        self.pins
            .values()
            .any(|p| p.address_space == space && p.guest_range.contains(addr))
    }

    /// Number of currently pinned extents.
    pub fn pin_count(&self) -> usize {
        self.pins.len()
    }

    /// Clears all tracked pinned extents (used during in-place rollback teardown),
    /// returning the number of pins removed.
    pub fn clear(&mut self) -> usize {
        let cleared = self.pins.len();
        self.pins.clear();
        cleared
    }

    /// Total number of pinned bytes across all address spaces.
    pub fn total_pinned_bytes(&self) -> u64 {
        self.pins
            .values()
            .fold(0u64, |acc, p| acc.saturating_add(p.extent.len))
    }

    /// Iterate over all currently tracked pinned extents.
    pub fn iter(&self) -> impl Iterator<Item = &PinnedExtent> {
        self.pins.values()
    }

    /// Capture a plain-data snapshot of all tracked pinned extents for
    /// blue-green warden handover.
    pub fn snapshot_state(&self) -> PinnedExtentSnapshot {
        PinnedExtentSnapshot {
            next_pin_id: self.next_pin_id.max(1),
            pins: self.pins.values().copied().collect(),
        }
    }

    /// Reconstruct a [`PinnedExtentTracker`] from a captured snapshot,
    /// validating alignment, uniqueness, monotonicity, and non-overlap.
    pub fn from_snapshot(snap: &PinnedExtentSnapshot) -> Result<Self, PinnedError> {
        if snap.next_pin_id == 0 {
            return Err(PinnedError::BackingError(
                "pinned snapshot next_pin_id must be non-zero".into(),
            ));
        }
        let mut tracker = Self {
            next_pin_id: snap.next_pin_id,
            pins: BTreeMap::new(),
        };
        for &entry in &snap.pins {
            if entry.id.0 == 0 || entry.id.0 >= snap.next_pin_id {
                return Err(PinnedError::BackingError(format!(
                    "pinned snapshot pin id {} out of range [1, {})",
                    entry.id.0, snap.next_pin_id
                )));
            }
            if entry.guest_range.len == 0
                || entry.guest_range.end().is_none()
                || !entry.guest_range.is_page_aligned(PINNED_PAGE_SIZE)
                || entry.extent.len != entry.guest_range.len
                || entry.extent.offset.checked_add(entry.extent.len).is_none()
            {
                return Err(PinnedError::InvalidRange {
                    guest_range: entry.guest_range,
                    extent_len: entry.extent.len,
                });
            }
            if tracker.pins.contains_key(&entry.id) {
                return Err(PinnedError::BackingError(format!(
                    "duplicate pin id {} in pinned snapshot",
                    entry.id.0
                )));
            }
            if let Some(existing) = tracker
                .pins_overlapping(entry.address_space, entry.guest_range)
                .first()
            {
                return Err(PinnedError::OverlappingPin {
                    guest_range: entry.guest_range,
                    existing_pin: existing.id,
                });
            }
            tracker.pins.insert(entry.id, entry);
        }
        Ok(tracker)
    }
}

/// Plain-data snapshot of [`PinnedExtentTracker`] for blue-green warden handover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedExtentSnapshot {
    pub next_pin_id: u64,
    pub pins: Vec<PinnedExtent>,
}

impl Default for PinnedExtentSnapshot {
    fn default() -> Self {
        Self {
            next_pin_id: 1,
            pins: Vec::new(),
        }
    }
}

/// Deterministic in-memory implementation of [`ExtentMemoryOps`] for tests and simulations.
#[derive(Debug, Default)]
pub struct InMemoryExtentBacking {
    next_backing_id: u64,
    extents: BTreeMap<u64, MockExtentData>,
    /// Mapping from `(AddressSpaceId, guest_start)` to `RegionId.0`.
    va_map: BTreeMap<(AddressSpaceId, u64), ExtentRun>,
}

#[derive(Clone, Debug)]
struct MockExtentData {
    bytes: Vec<u8>,
    shared: bool,
}

impl InMemoryExtentBacking {
    pub fn new() -> Self {
        Self {
            next_backing_id: 1,
            extents: BTreeMap::new(),
            va_map: BTreeMap::new(),
        }
    }

    /// Allocate a new backing extent and map it into `space` at `guest_range`.
    pub fn alloc_extent(
        &mut self,
        space: AddressSpaceId,
        guest_range: GuestRange,
        initial: Vec<u8>,
        shared: bool,
    ) -> ExtentRun {
        let id = self.next_backing_id;
        self.next_backing_id += 1;
        let run = ExtentRun {
            region: rvisor_kernel_core::RegionId(id),
            offset: 0,
            len: initial.len() as u64,
        };
        self.extents.insert(
            id,
            MockExtentData {
                bytes: initial,
                shared,
            },
        );
        self.va_map.insert((space, guest_range.start), run);
        run
    }

    /// Allocate a sub-extent mapping `[sub_offset, sub_offset + guest_range.len)` of a backing buffer.
    pub fn alloc_sub_extent(
        &mut self,
        space: AddressSpaceId,
        guest_range: GuestRange,
        backing_bytes: Vec<u8>,
        sub_offset: u64,
        shared: bool,
    ) -> Result<ExtentRun, PinnedError> {
        let end = sub_offset
            .checked_add(guest_range.len)
            .ok_or(PinnedError::InvalidRange {
                guest_range,
                extent_len: backing_bytes.len() as u64,
            })?;
        if end > backing_bytes.len() as u64 {
            return Err(PinnedError::InvalidRange {
                guest_range,
                extent_len: backing_bytes.len() as u64,
            });
        }
        let id = self.next_backing_id;
        self.next_backing_id += 1;
        let run = ExtentRun {
            region: rvisor_kernel_core::RegionId(id),
            offset: sub_offset,
            len: guest_range.len,
        };
        self.extents.insert(
            id,
            MockExtentData {
                bytes: backing_bytes,
                shared,
            },
        );
        self.va_map.insert((space, guest_range.start), run);
        Ok(run)
    }

    /// Simulate a host device DMA write directly to a backing extent at relative `offset`,
    /// honoring `extent.offset..extent.offset + extent.len` and bypassing CPU page tables.
    pub fn simulate_dma_write(
        &mut self,
        extent: ExtentRun,
        offset: usize,
        data: &[u8],
    ) -> Result<(), PinnedError> {
        let entry = self
            .extents
            .get_mut(&extent.region.0)
            .ok_or_else(|| PinnedError::BackingError("unknown extent backing".into()))?;
        let rel_end = offset
            .checked_add(data.len())
            .ok_or_else(|| PinnedError::BackingError("DMA write overflow".into()))?;
        if (rel_end as u64) > extent.len {
            return Err(PinnedError::BackingError(
                "DMA write exceeds extent length".into(),
            ));
        }
        let base = usize::try_from(extent.offset)
            .map_err(|_| PinnedError::BackingError("extent offset overflow".into()))?;
        let abs_start = base
            .checked_add(offset)
            .ok_or_else(|| PinnedError::BackingError("DMA start overflow".into()))?;
        let abs_end = base
            .checked_add(rel_end)
            .ok_or_else(|| PinnedError::BackingError("DMA end overflow".into()))?;
        if abs_end > entry.bytes.len() {
            return Err(PinnedError::BackingError("DMA write out of bounds".into()));
        }
        entry.bytes[abs_start..abs_end].copy_from_slice(data);
        Ok(())
    }

    /// Simulate a guest CPU write to `(space, guest_start)` with standard CoW semantics:
    /// if the mapped extent is shared, a CoW fault moves the writer to a new backing!
    pub fn simulate_guest_cpu_write(
        &mut self,
        space: AddressSpaceId,
        guest_start: u64,
        offset: usize,
        data: &[u8],
    ) -> Result<ExtentRun, PinnedError> {
        let current = *self
            .va_map
            .get(&(space, guest_start))
            .ok_or_else(|| PinnedError::BackingError("unmapped guest VA".into()))?;
        let is_shared = self.is_extent_shared(current);
        let active_run = if is_shared {
            self.break_sharing(space, GuestRange::new(guest_start, current.len), current)?
        } else {
            current
        };
        self.simulate_dma_write(active_run, offset, data)?;
        Ok(active_run)
    }

    /// Look up the [`ExtentRun`] currently mapped at `(space, guest_start)`.
    pub fn mapped_extent(&self, space: AddressSpaceId, guest_start: u64) -> Option<ExtentRun> {
        self.va_map.get(&(space, guest_start)).copied()
    }

    /// Read the current raw bytes stored in the slice covered by `extent`.
    pub fn extent_bytes(&self, extent: ExtentRun) -> Option<&[u8]> {
        let entry = self.extents.get(&extent.region.0)?;
        let start = usize::try_from(extent.offset).ok()?;
        let len = usize::try_from(extent.len).ok()?;
        let end = start.checked_add(len)?;
        entry.bytes.get(start..end)
    }
}

impl ExtentMemoryOps for InMemoryExtentBacking {
    fn is_extent_shared(&self, extent: ExtentRun) -> bool {
        self.extents.get(&extent.region.0).is_some_and(|e| e.shared)
    }

    fn break_sharing(
        &mut self,
        space: AddressSpaceId,
        guest_range: GuestRange,
        extent: ExtentRun,
    ) -> Result<ExtentRun, PinnedError> {
        let slice = {
            let orig = self
                .extents
                .get(&extent.region.0)
                .ok_or_else(|| PinnedError::BackingError("unknown extent backing".into()))?;
            let start = usize::try_from(extent.offset)
                .map_err(|_| PinnedError::BackingError("offset overflow".into()))?;
            let len = usize::try_from(extent.len)
                .map_err(|_| PinnedError::BackingError("length overflow".into()))?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| PinnedError::BackingError("extent range overflow".into()))?;
            if end > orig.bytes.len() {
                return Err(PinnedError::BackingError(
                    "break_sharing extent out of bounds".into(),
                ));
            }
            orig.bytes[start..end].to_vec()
        };
        let new_id = self.next_backing_id;
        self.next_backing_id += 1;
        let new_run = ExtentRun {
            region: rvisor_kernel_core::RegionId(new_id),
            offset: 0,
            len: extent.len,
        };
        self.extents.insert(
            new_id,
            MockExtentData {
                bytes: slice,
                shared: false,
            },
        );
        self.va_map.insert((space, guest_range.start), new_run);
        Ok(new_run)
    }

    fn read_extent(&self, extent: ExtentRun, out: &mut [u8]) -> Result<(), PinnedError> {
        let entry = self
            .extents
            .get(&extent.region.0)
            .ok_or_else(|| PinnedError::BackingError("unknown extent backing".into()))?;
        let start = usize::try_from(extent.offset)
            .map_err(|_| PinnedError::BackingError("offset overflow".into()))?;
        let end = start
            .checked_add(out.len())
            .ok_or_else(|| PinnedError::BackingError("length overflow".into()))?;
        if end > entry.bytes.len() {
            return Err(PinnedError::BackingError(
                "extent read out of bounds".into(),
            ));
        }
        out.copy_from_slice(&entry.bytes[start..end]);
        Ok(())
    }

    fn alloc_private_extent_copy(
        &mut self,
        child_space: AddressSpaceId,
        guest_range: GuestRange,
        bytes: &[u8],
    ) -> Result<ExtentRun, PinnedError> {
        Ok(self.alloc_extent(child_space, guest_range, bytes.to_vec(), false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_breaks_sharing_and_enforces_close_cleanup() {
        let mut backing = InMemoryExtentBacking::new();
        let space = AddressSpaceId(1);
        let range = GuestRange::new(0x10_0000, 4096);
        let shared_ext = backing.alloc_extent(space, range, vec![0xAB; 4096], true);

        let mut tracker = PinnedExtentTracker::new();
        let fd = BrokerFdId(7);
        let pin = tracker
            .pin_range(fd, space, range, shared_ext, None, &mut backing)
            .unwrap();
        assert_ne!(pin.extent, shared_ext);
        assert!(!backing.is_extent_shared(pin.extent));

        // Closing without unpinning MUST fail.
        assert!(matches!(
            tracker.assert_unpinned_before_close(fd),
            Err(PinnedError::LeakedPinsOnClose {
                fd: BrokerFdId(7),
                ..
            })
        ));

        tracker.unpin(pin.id).unwrap();
        tracker.assert_unpinned_before_close(fd).unwrap();
    }

    #[test]
    fn pause_copy_requires_quiesced_device() {
        let mut backing = InMemoryExtentBacking::new();
        let space = AddressSpaceId(1);
        let range = GuestRange::new(0x20_0000, 4096);
        let ext = backing.alloc_extent(space, range, vec![0x11; 4096], false);

        let mut tracker = PinnedExtentTracker::new();
        let pin = tracker
            .pin_range(BrokerFdId(3), space, range, ext, None, &mut backing)
            .unwrap();

        assert_eq!(
            tracker.copy_pinned_during_pause(false, &backing),
            Err(PinnedError::DeviceNotQuiesced)
        );

        // Simulate device DMA write bypassing page tables.
        backing
            .simulate_dma_write(pin.extent, 0, &[0xDE, 0xAD, 0xBE, 0xEF])
            .unwrap();

        let snap = tracker.copy_pinned_during_pause(true, &backing).unwrap();
        assert_eq!(snap.len(), 1);
        assert_eq!(&snap[0].bytes[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);
    }
}
