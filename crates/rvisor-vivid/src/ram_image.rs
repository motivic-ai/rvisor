//! Guest RAM image pieces, image-offset translation, and the image-offset [`RamImage`] handle.
//!
//! Public types here expose only plain image offsets, byte slices, and borrowed file descriptors
//! so callers such as the storage swath do not pull in KVM details.

use core::fmt;
use std::fs::File;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, Weak};

use rvisor_kernel_platform::{GuestRam, MissingWatch};

use crate::error::Error;
use crate::mem::GuestAddress;

/// One page-aligned file range backing a contiguous span of the raw guest RAM image.
///
/// The raw guest RAM image concatenates the architecture's guest RAM regions in
/// ascending guest-physical order with no header or padding. Image ranges not
/// covered by any piece read as zero.
#[derive(Copy, Clone, Debug)]
pub struct RamPiece<'a> {
    /// Byte offset in the raw guest RAM image.
    pub image_offset: u64,
    /// Readable regular file descriptor supplying the bytes.
    pub file: BorrowedFd<'a>,
    /// Byte offset within `file`.
    pub file_offset: u64,
    /// Byte length of the piece.
    pub len: u64,
}

/// One slice of a [`RamPiece`] translated onto a single guest RAM region.
#[derive(Copy, Clone, Debug)]
pub(crate) struct RegionPiece<'a> {
    /// Index into the architecture's ascending guest-physical region list.
    pub region_index: usize,
    /// Byte offset within that region.
    pub region_offset: u64,
    /// File descriptor from the source [`RamPiece`].
    pub file: BorrowedFd<'a>,
    /// Byte offset within `file` for this slice.
    pub file_offset: u64,
    /// Byte length of this slice.
    pub len: u64,
}

/// One sub-range of an image-offset span translated onto a single guest RAM region.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct RegionRange {
    /// Index into the architecture's ascending guest-physical region list.
    pub region_index: usize,
    /// Byte offset within that region.
    pub region_offset: u64,
    /// Byte length within that region.
    pub len: u64,
}

fn total_region_bytes(regions: &[(GuestAddress, u64)]) -> Result<u64, Error> {
    let mut total = 0u64;
    for &(_, len) in regions {
        total = total
            .checked_add(len)
            .ok_or(Error::RamSizeOverflow { bytes: total })?;
    }
    Ok(total)
}

fn check_aligned(field: &'static str, value: u64, page_size: u64) -> Result<(), Error> {
    if !value.is_multiple_of(page_size) {
        return Err(Error::RamPieceNotAligned {
            field,
            value,
            align: page_size,
        });
    }
    Ok(())
}

fn check_image_bounds(image_offset: u64, len: u64, ram_bytes: u64) -> Result<u64, Error> {
    let image_end = image_offset
        .checked_add(len)
        .ok_or(Error::RamPieceOutOfBounds {
            image_offset,
            len,
            ram_bytes,
        })?;
    if image_end > ram_bytes {
        return Err(Error::RamPieceOutOfBounds {
            image_offset,
            len,
            ram_bytes,
        });
    }
    Ok(image_end)
}

fn validate_aligned_image_span(
    image_offset: u64,
    file_offset: Option<u64>,
    len: u64,
    page_size: u64,
    ram_bytes: u64,
) -> Result<u64, Error> {
    if len == 0 {
        return Err(Error::RamPieceEmpty);
    }
    check_aligned("image_offset", image_offset, page_size)?;
    if let Some(fo) = file_offset {
        check_aligned("file_offset", fo, page_size)?;
    }
    check_aligned("len", len, page_size)?;
    check_image_bounds(image_offset, len, ram_bytes)
}

/// Translates `[image_offset, image_offset + len)` over `regions` (in ascending
/// guest-physical order), splitting at region boundaries.
pub(crate) fn translate_image_range(
    regions: &[(GuestAddress, u64)],
    image_offset: u64,
    len: u64,
) -> Result<Vec<RegionRange>, Error> {
    let ram_bytes = total_region_bytes(regions)?;
    let image_end = check_image_bounds(image_offset, len, ram_bytes)?;
    if len == 0 {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut cursor = 0u64;
    for (region_index, &(_, region_len)) in regions.iter().enumerate() {
        let region_end = cursor + region_len;
        let lo = image_offset.max(cursor);
        let hi = image_end.min(region_end);
        if lo < hi {
            out.push(RegionRange {
                region_index,
                region_offset: lo - cursor,
                len: hi - lo,
            });
        }
        cursor = region_end;
    }
    Ok(out)
}

fn validate_piece_file(file: BorrowedFd<'_>, file_offset: u64, len: u64) -> Result<(), Error> {
    let dup = file.try_clone_to_owned().map_err(|e| Error::Io(e.kind()))?;
    let file = File::from(dup);
    let meta = file.metadata().map_err(|e| Error::Io(e.kind()))?;
    if !meta.is_file() {
        return Err(Error::RamPieceNotRegularFile);
    }
    let file_len = meta.len();
    let Some(file_end) = file_offset.checked_add(len) else {
        return Err(Error::RamPieceFileTooShort {
            file_offset,
            len,
            file_len,
        });
    };
    if i64::try_from(file_end).is_err() || file_end > file_len {
        return Err(Error::RamPieceFileTooShort {
            file_offset,
            len,
            file_len,
        });
    }
    Ok(())
}

struct RamImageInner {
    layout: Vec<(GuestAddress, u64)>,
    // Weak, so that a clone kept past the machine does not keep its RAM mapped.
    rams: Vec<Weak<GuestRam>>,
    ram_bytes: u64,
    page_size: u64,
    missing: Vec<(u64, u64)>,
    // A call holds the read side from its first check to its last placement, so a change of
    // phase waits for calls in flight and no call straddles one.
    phase: RwLock<Phase>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Phase {
    /// Inside `prepare`: places anywhere in the image.
    Preparing,
    /// Every missing range has a live watch: supplies missing ranges only.
    Watching,
    /// Places nothing.
    Closed,
}

impl RamImageInner {
    fn phase(&self) -> RwLockReadGuard<'_, Phase> {
        self.phase.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_phase(&self, phase: Phase) {
        *self.phase.write().unwrap_or_else(PoisonError::into_inner) = phase;
    }

    /// The memory of a region, which is gone once the machine is.
    fn ram(&self, region_index: usize) -> Result<Arc<GuestRam>, Error> {
        self.rams
            .get(region_index)
            .and_then(Weak::upgrade)
            .ok_or(Error::RamImageClosed)
    }

    fn is_covered_by_missing(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        let idx = self.missing.partition_point(|&(s, _)| s <= start);
        idx.checked_sub(1)
            .and_then(|i| self.missing.get(i))
            .is_some_and(|&(s, e)| s <= start && end <= e)
    }
}

/// Handle over a machine's guest RAM regions addressed by raw image offset.
///
/// Inside `restore_partial`'s `prepare` callback it places resident ranges anywhere in the image
/// (`fill` accepts any byte range). Once `prepare` returns it supplies declared missing ranges
/// only (`fill` requires host-page alignment) and refuses calls reaching outside them.
///
/// The handle is closed, and every call returns [`Error::RamImageClosed`] having placed nothing,
/// when `prepare` fails or panics, while `restore_partial` sets up the watches, when
/// `restore_partial` fails later, and from the moment the machine is torn down. A clone on
/// another thread sees the same phase: a call in flight completes before the phase changes.
/// A clone does not keep guest RAM: the memory is unmapped with the machine, whatever clones
/// remain.
#[derive(Clone)]
pub struct RamImage {
    inner: Arc<RamImageInner>,
}

const _: () = {
    fn assert_clone_send_sync<T: Clone + Send + Sync>() {}
    let _ = assert_clone_send_sync::<RamImage>;
};

impl fmt::Debug for RamImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RamImage")
            .field("ram_bytes", &self.inner.ram_bytes)
            .field("page_size", &self.inner.page_size)
            .field("regions", &self.inner.rams.len())
            .field("phase", &*self.inner.phase())
            .finish()
    }
}

impl RamImage {
    pub(crate) fn new(
        region_rams: &[(GuestAddress, Arc<GuestRam>)],
        page_size: u64,
        merged_missing: Vec<(u64, u64)>,
    ) -> Result<Self, Error> {
        if page_size == 0 {
            return Err(Error::RamPieceNotAligned {
                field: "len",
                value: 0,
                align: 0,
            });
        }
        let layout: Vec<(GuestAddress, u64)> = region_rams
            .iter()
            .map(|(base, ram)| (*base, ram.len()))
            .collect();
        let ram_bytes = total_region_bytes(&layout)?;
        let rams = region_rams
            .iter()
            .map(|(_, ram)| Arc::downgrade(ram))
            .collect();
        Ok(Self {
            inner: Arc::new(RamImageInner {
                layout,
                rams,
                ram_bytes,
                page_size,
                missing: merged_missing,
                phase: RwLock::new(Phase::Preparing),
            }),
        })
    }

    /// Waits for calls in flight, then refuses every later one.
    pub(crate) fn close(&self) {
        self.inner.set_phase(Phase::Closed);
    }

    /// Opens the handle for missing ranges only. Every missing range must have a live watch.
    pub(crate) fn start_watching(&self) {
        self.inner.set_phase(Phase::Watching);
    }

    /// Returns the host page size in bytes.
    #[inline]
    pub fn host_page_size(&self) -> u64 {
        self.inner.page_size
    }

    /// Privately maps `[file_offset, file_offset + len)` of `file` at `image_offset`.
    pub fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> Result<(), Error> {
        let phase = self.inner.phase();
        if *phase == Phase::Closed {
            return Err(Error::RamImageClosed);
        }
        let image_end = validate_aligned_image_span(
            image_offset,
            Some(file_offset),
            len,
            self.inner.page_size,
            self.inner.ram_bytes,
        )?;
        if *phase == Phase::Watching && !self.inner.is_covered_by_missing(image_offset, image_end) {
            return Err(Error::RamPieceOutsideMissing { image_offset, len });
        }
        validate_piece_file(file, file_offset, len)?;

        let ranges = translate_image_range(&self.inner.layout, image_offset, len)?;
        let mut consumed = 0u64;
        for range in ranges {
            let ram = self.inner.ram(range.region_index)?;
            ram.map_piece(range.region_offset, file, file_offset + consumed, range.len)
                .map_err(Error::Platform)?;
            consumed += range.len;
        }
        Ok(())
    }

    /// Writes `bytes` at `image_offset` during `prepare`, or fills whole host pages inside
    /// declared missing ranges after `prepare`.
    pub fn fill(&self, image_offset: u64, bytes: &[u8]) -> Result<(), Error> {
        let phase = self.inner.phase();
        if *phase == Phase::Closed {
            return Err(Error::RamImageClosed);
        }
        let len = u64::try_from(bytes.len()).map_err(|_| Error::RamPieceOutOfBounds {
            image_offset,
            len: u64::MAX,
            ram_bytes: self.inner.ram_bytes,
        })?;
        let image_end = check_image_bounds(image_offset, len, self.inner.ram_bytes)?;

        let missing_only = *phase == Phase::Watching;
        if missing_only {
            check_aligned("image_offset", image_offset, self.inner.page_size)?;
            check_aligned("len", len, self.inner.page_size)?;
            if len == 0 {
                return Ok(());
            }
            if !self.inner.is_covered_by_missing(image_offset, image_end) {
                return Err(Error::RamPieceOutsideMissing { image_offset, len });
            }
        } else if len == 0 {
            return Ok(());
        }

        let ranges = translate_image_range(&self.inner.layout, image_offset, len)?;
        let mut consumed = 0usize;
        for range in ranges {
            let slice_len = usize::try_from(range.len).map_err(|_| Error::RamPieceOutOfBounds {
                image_offset,
                len,
                ram_bytes: self.inner.ram_bytes,
            })?;
            let slice =
                bytes
                    .get(consumed..consumed + slice_len)
                    .ok_or(Error::RamPieceOutOfBounds {
                        image_offset,
                        len,
                        ram_bytes: self.inner.ram_bytes,
                    })?;
            let ram = self.inner.ram(range.region_index)?;
            if missing_only {
                ram.fill(range.region_offset, slice)
                    .map_err(Error::Platform)?;
            } else {
                ram.write(range.region_offset, slice)
                    .map_err(Error::Platform)?;
            }
            consumed += slice_len;
        }
        Ok(())
    }
}

/// A machine's [`RamImage`] and the watches over its missing ranges, ended in the one safe order:
/// the handle is closed before any watch is dropped, because a platform `map_piece` on a region
/// with no watch replaces the mapping instead of refusing.
pub(crate) struct WatchedImage {
    image: RamImage,
    watches: Vec<MissingWatch>,
}

impl WatchedImage {
    /// Takes over `image`, still in the phase `prepare` uses.
    pub(crate) fn new(image: RamImage) -> Self {
        Self {
            image,
            watches: Vec::new(),
        }
    }

    /// Ends `prepare`'s phase, runs `make` with the handle closed, and opens the handle for the
    /// missing ranges once the watches `make` returns exist. If `make` fails the handle stays
    /// closed.
    pub(crate) fn watch(
        &mut self,
        make: impl FnOnce() -> Result<Vec<MissingWatch>, Error>,
    ) -> Result<(), Error> {
        self.image.close();
        self.watches = make()?;
        self.image.start_watching();
        Ok(())
    }
}

impl Drop for WatchedImage {
    fn drop(&mut self) {
        self.image.close();
        self.watches.clear();
    }
}

pub(crate) struct RegionMissingPlan {
    pub region_index: usize,
    pub image_base: u64,
    pub ranges: Vec<(u64, u64)>,
}

pub(crate) struct PlannedMissing {
    pub merged_image_ranges: Vec<(u64, u64)>,
    pub per_region: Vec<RegionMissingPlan>,
}

/// Validates declared missing `(image_offset, len)` ranges against `regions` and `page_size`,
/// merges adjacent ranges, and splits them onto individual regions.
pub(crate) fn plan_missing_ranges(
    regions: &[(GuestAddress, u64)],
    missing: &[(u64, u64)],
    page_size: u64,
) -> Result<PlannedMissing, Error> {
    if page_size == 0 {
        return Err(Error::RamPieceNotAligned {
            field: "len",
            value: 0,
            align: 0,
        });
    }
    let ram_bytes = total_region_bytes(regions)?;

    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(missing.len());
    for &(image_offset, len) in missing {
        let image_end = validate_aligned_image_span(image_offset, None, len, page_size, ram_bytes)?;
        spans.push((image_offset, image_end));
    }

    spans.sort_unstable_by_key(|&(start, _)| start);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some((_, prev_end)) = merged.last_mut() {
            if start < *prev_end {
                return Err(Error::RamPieceOverlap);
            }
            if start == *prev_end {
                *prev_end = end;
                continue;
            }
        }
        merged.push((start, end));
    }

    let mut region_bases = Vec::with_capacity(regions.len());
    let mut cursor = 0u64;
    for &(_, len) in regions {
        region_bases.push(cursor);
        cursor += len;
    }

    let mut by_region: Vec<Vec<(u64, u64)>> = vec![Vec::new(); regions.len()];
    for &(start, end) in &merged {
        let ranges = translate_image_range(regions, start, end - start)?;
        for range in ranges {
            if let Some(slot) = by_region.get_mut(range.region_index) {
                slot.push((range.region_offset, range.len));
            }
        }
    }

    let per_region = by_region
        .into_iter()
        .enumerate()
        .filter(|(_, ranges)| !ranges.is_empty())
        .map(|(region_index, ranges)| RegionMissingPlan {
            region_index,
            image_base: region_bases[region_index],
            ranges,
        })
        .collect();

    Ok(PlannedMissing {
        merged_image_ranges: merged,
        per_region,
    })
}

/// Validates `pieces` against `regions` and `page_size`, checking alignment,
/// image bounds, non-overlap, and backing file lengths, then splits each piece
/// across region boundaries.
pub(crate) fn plan_ram_pieces<'a>(
    regions: &[(GuestAddress, u64)],
    pieces: &[RamPiece<'a>],
    page_size: u64,
) -> Result<Vec<RegionPiece<'a>>, Error> {
    if page_size == 0 {
        return Err(Error::RamPieceNotAligned {
            field: "len",
            value: 0,
            align: page_size,
        });
    }
    let ram_bytes = total_region_bytes(regions)?;

    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let image_end = validate_aligned_image_span(
            piece.image_offset,
            Some(piece.file_offset),
            piece.len,
            page_size,
            ram_bytes,
        )?;
        spans.push((piece.image_offset, image_end));
    }

    spans.sort_unstable_by_key(|&(start, _)| start);
    for pair in spans.windows(2) {
        if let &[(_, first_end), (second_start, _)] = pair
            && first_end > second_start
        {
            return Err(Error::RamPieceOverlap);
        }
    }

    for piece in pieces {
        validate_piece_file(piece.file, piece.file_offset, piece.len)?;
    }

    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let ranges = translate_image_range(regions, piece.image_offset, piece.len)?;
        let mut consumed = 0u64;
        for range in ranges {
            out.push(RegionPiece {
                region_index: range.region_index,
                region_offset: range.region_offset,
                file: piece.file,
                file_offset: piece.file_offset + consumed,
                len: range.len,
            });
            consumed += range.len;
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "ram_image_test.rs"]
mod tests;
