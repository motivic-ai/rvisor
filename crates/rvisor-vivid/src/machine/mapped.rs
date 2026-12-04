//! Persistent-memory (`Mapped`, `LazyMapped`, `MappedMemory`) devices for a Vivid machine.

use std::fs::File;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard, Weak};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{GuestRam, MissingWatch, dirty_page_bytes};

use crate::error::Error;
use crate::mem::GuestAddress;
use crate::output::lock_unpoison;
use crate::pmem::PMEM_ALIGN;
use crate::ram_image::plan_missing_ranges;

use super::build::VividArch;

/// The memory of one persistent-memory disk.
pub enum Mapped {
    /// The whole of a file, mapped privately: the guest's writes never reach it. The file must
    /// not shrink while the machine has it: a guest's read of a range that is gone does not
    /// complete, and the machine does not end with an error for it.
    File(File),
    /// Memory with nothing in it at start, supplied when the guest first touches it.
    Lazy(LazyMapped),
}

impl From<File> for Mapped {
    fn from(file: File) -> Self {
        Self::File(file)
    }
}

/// Memory of `len` bytes that `resolve` supplies.
///
/// `resolve(memory, offset, len)` is called for each first touch of a page that has not been
/// supplied, with the page's range, on the one thread the device has for it. The calls come
/// one at a time: while it works on one page, every other first touch of the device waits
/// behind it. The vCPU or monitor thread that touched the page waits until that page is
/// there; `resolve` may supply more than it was asked for. It must return.
///
/// If it fails, or returns without supplying the page, the page stays inaccessible. A vCPU
/// that touches it ends the machine with [`super::MachineExit::Error`], and a device thread that
/// touches it, through a buffer the guest handed a device, ends it with
/// [`super::MachineExit::DeviceError`]. [`super::Machine::read_guest_memory`] returns the platform
/// error for it and the machine runs on. Retry what can be retried inside it.
/// Needs kernel-mode `userfaultfd` on the host.
///
/// Pages can also be supplied before the guest touches them, from any thread, through
/// [`super::Machine::mapped_memory`]; `resolve` is not called for a page that is there.
///
/// With `missing`, only those ranges are `resolve`'s to supply. The rest is never asked for:
/// it holds what `prepare` put there and reads as zeroes elsewhere, and a page the guest
/// writes there is the machine's own like any other.
pub struct LazyMapped {
    /// Bytes of memory the guest sees.
    pub len: u64,
    /// The `(offset, len)` ranges `resolve` supplies, or `None` for all of the memory. A range
    /// is whole host pages, not empty, inside the memory, and overlaps no other; anything
    /// else is refused by a start and by a restore with the error
    /// [`super::Machine::restore_partial`] gives for its ranges. With no range at all nothing is
    /// watched, `resolve` is never called, and the host needs no `userfaultfd`.
    pub missing: Option<Vec<(u64, u64)>>,
    /// Called once while the machine is built, before any range is watched, to place what is
    /// already on the host. Inside it the handle places outside `missing` only, replacing
    /// what is there, and [`MappedMemory::fill`] takes any range of bytes. If it fails the
    /// machine is not built.
    pub prepare: Option<MappedPrepare>,
    /// Supplies the pages of a range.
    pub resolve: MappedResolver,
}

/// What [`LazyMapped::prepare`] is: `(memory)`.
pub type MappedPrepare = Box<dyn FnOnce(&MappedMemory) -> Result<(), PlatformError> + Send>;

/// A [`LazyMapped`] resolver: `(memory, offset, len)`.
pub type MappedResolver =
    Box<dyn FnMut(&MappedMemory, u64, u64) -> Result<(), PlatformError> + Send>;

/// What [`super::Machine::save_mapped`] hands pages to: `(offset, bytes)`.
pub type MappedSink<'a> = dyn FnMut(u64, &[u8]) -> Result<(), Error> + 'a;

/// What the pages of a [`LazyMapped`] device are supplied through: by its resolver, and by any
/// thread that holds a clone ([`super::Machine::mapped_memory`]). Offsets and lengths are
/// multiples of the host page size. A page that is already there is left as it is, so a range may
/// be supplied twice, by two threads at once, or after the guest wrote to it.
///
/// Once the machine is built it supplies the ranges the device's resolver has
/// ([`LazyMapped::missing`]) and refuses any other with [`PlatformError::InvalidArgument`]:
/// outside them a page is the guest's from the start. It does not keep the machine's
/// memory: from the moment the machine is torn down every call is refused the same way.
#[derive(Clone)]
pub struct MappedMemory {
    inner: Arc<MappedInner>,
}

struct MappedInner {
    ram: Weak<GuestRam>,
    /// The ranges the resolver supplies, as `(start, end)`, ascending and merged.
    watched: Vec<(u64, u64)>,
    /// Where `prepare` placed, by a copy or a file piece, as `(start, end)`; ascending and
    /// merged once the device is watched.
    placed: Mutex<Vec<(u64, u64)>>,
    // A call holds the read side while it places, so a change of phase waits for the calls
    // in flight and none straddles one.
    phase: RwLock<MappedPhase>,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum MappedPhase {
    /// Inside `prepare`: places outside the watched ranges, replacing what is there.
    Preparing,
    /// Supplies the pages of the watched ranges that are still missing.
    Watching,
    /// Places nothing.
    Closed,
}

/// Whether `[start, end)` reaches into one of `ranges`, which are `(start, end)`, ascending
/// and apart.
fn reaches(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    let next = ranges.partition_point(|&(_, range_end)| range_end <= start);
    ranges
        .get(next)
        .is_some_and(|&(range_start, _)| range_start < end)
}

/// Whether one of `ranges` holds all of `[start, end)`.
fn holds(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    let next = ranges.partition_point(|&(_, range_end)| range_end <= start);
    ranges
        .get(next)
        .is_some_and(|&(range_start, range_end)| range_start <= start && end <= range_end)
}

impl MappedMemory {
    pub(super) fn new(ram: &Arc<GuestRam>, watched: Vec<(u64, u64)>) -> Self {
        Self {
            inner: Arc::new(MappedInner {
                ram: Arc::downgrade(ram),
                watched,
                placed: Mutex::new(Vec::new()),
                phase: RwLock::new(MappedPhase::Preparing),
            }),
        }
    }

    /// Waits for the calls in flight; none is let through until the guard is dropped.
    fn phase_mut(&self) -> RwLockWriteGuard<'_, MappedPhase> {
        self.inner
            .phase
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends `prepare`'s phase. Every watched range must have its watch by now.
    pub(super) fn start_watching(&self) {
        // The phase first, as a call takes it before it records: none records after the merge.
        let mut phase = self.phase_mut();
        let mut placed = lock_unpoison(&self.inner.placed);
        placed.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(placed.len());
        for &(start, end) in placed.iter() {
            match merged.last_mut() {
                Some((_, last_end)) if start <= *last_end => *last_end = end.max(*last_end),
                _ => merged.push((start, end)),
            }
        }
        *placed = merged;
        *phase = MappedPhase::Watching;
    }

    /// Waits for calls in flight, then refuses every later one.
    fn close(&self) {
        *self.phase_mut() = MappedPhase::Closed;
    }

    /// Whether `[start, end)` reads as zeroes until the machine writes there: no resolver
    /// supplies it and `prepare` placed nothing in it.
    pub(super) fn starts_as_zeroes(&self, start: u64, end: u64) -> bool {
        !reaches(&self.inner.watched, start, end)
            && !reaches(&lock_unpoison(&self.inner.placed), start, end)
    }

    /// Runs `place` on the device's memory if this phase lets `[offset, offset + len)` be
    /// placed.
    fn place(
        &self,
        offset: u64,
        len: u64,
        place: impl FnOnce(&GuestRam, MappedPhase) -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        let phase = self
            .inner
            .phase
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let ram = self
            .inner
            .ram
            .upgrade()
            .ok_or(PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        let watched = &self.inner.watched;
        let allowed = match *phase {
            MappedPhase::Preparing => !reaches(watched, offset, end),
            MappedPhase::Watching => len == 0 || holds(watched, offset, end),
            MappedPhase::Closed => false,
        };
        if !allowed {
            return Err(PlatformError::InvalidArgument);
        }
        place(&ram, *phase)?;
        if *phase == MappedPhase::Preparing && len != 0 {
            lock_unpoison(&self.inner.placed).push((offset, end));
        }
        Ok(())
    }

    /// Copies `bytes` in at `offset`.
    pub fn fill(&self, offset: u64, bytes: &[u8]) -> Result<(), PlatformError> {
        let len = u64::try_from(bytes.len()).map_err(|_| PlatformError::InvalidArgument)?;
        self.place(offset, len, |ram, phase| match phase {
            MappedPhase::Preparing => ram.write(offset, bytes),
            _ => ram.fill(offset, bytes),
        })
    }

    /// Maps `len` bytes of `file` from `file_offset` privately at `offset`, without a copy.
    pub fn map_piece(
        &self,
        offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> Result<(), PlatformError> {
        self.place(offset, len, |ram, _| {
            ram.map_piece(offset, file, file_offset, len)
        })
    }
}

/// A [`LazyMapped`] device's handle and its watch, ended in the one safe order: the handle is
/// closed before the watch is dropped, because a platform `map_piece` on memory with no watch
/// replaces what is there.
pub(super) struct LazyDevice {
    pub(super) memory: MappedMemory,
    pub(super) _watch: Option<MissingWatch>,
}

impl Drop for LazyDevice {
    fn drop(&mut self) {
        self.memory.close();
    }
}

/// The ranges of a [`LazyMapped`] device of `len` bytes that its resolver supplies, as
/// `(offset, len)`, ascending and merged.
pub(super) fn watched_ranges(
    len: u64,
    missing: Option<&[(u64, u64)]>,
) -> Result<Vec<(u64, u64)>, Error> {
    let Some(missing) = missing else {
        return Ok(vec![(0, len)]);
    };
    let planned = plan_missing_ranges(&[(GuestAddress(0), len)], missing, dirty_page_bytes())?;
    Ok(planned
        .per_region
        .into_iter()
        .flat_map(|region| region.ranges)
        .collect())
}

pub(super) fn mapped_end(start: GuestAddress, len: u64, limit: u64) -> Result<u64, Error> {
    start
        .raw()
        .checked_add(len)
        .filter(|&end| end <= limit)
        .ok_or(Error::Device(
            "a mapped file does not fit in the guest's address space",
        ))
}

/// Where each mapped device's memory goes and how long it is, in the order given.
pub(super) fn place_mapped<A: VividArch>(
    ram_bytes: u64,
    mapped: &[Mapped],
    limit: u64,
) -> Result<Vec<(GuestAddress, u64)>, Error> {
    let mut next = A::device_memory_start(ram_bytes);
    let mut placed = Vec::with_capacity(mapped.len());
    for device in mapped {
        let len = match device {
            Mapped::File(file) => file.metadata().map_err(|e| Error::Io(e.kind()))?.len(),
            Mapped::Lazy(lazy) => lazy.len,
        };
        if len == 0 || !len.is_multiple_of(PMEM_ALIGN) {
            return Err(Error::Device(
                "a mapped file's length is not a non-zero multiple of 2 MiB",
            ));
        }
        if let Mapped::Lazy(lazy) = device {
            watched_ranges(len, lazy.missing.as_deref())?;
        }
        let start = next.ok_or(Error::Device(
            "no guest address available for a mapped file",
        ))?;
        next = Some(GuestAddress(mapped_end(start, len, limit)?));
        placed.push((start, len));
    }
    Ok(placed)
}
