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

/// Translates `[image_offset, image_offset + len)` over `regions` (in ascending
/// guest-physical order), splitting at region boundaries.
pub(crate) fn translate_image_range(
    regions: &[(GuestAddress, u64)],
    image_offset: u64,
    len: u64,
) -> Result<Vec<RegionRange>, Error> {
    let ram_bytes = total_region_bytes(regions)?;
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
        if len == 0 {
            return Err(Error::RamPieceEmpty);
        }
        let ps = self.inner.page_size;
        if !image_offset.is_multiple_of(ps) {
            return Err(Error::RamPieceNotAligned {
                field: "image_offset",
                value: image_offset,
                align: ps,
            });
        }
        if !file_offset.is_multiple_of(ps) {
            return Err(Error::RamPieceNotAligned {
                field: "file_offset",
                value: file_offset,
                align: ps,
            });
        }
        if !len.is_multiple_of(ps) {
            return Err(Error::RamPieceNotAligned {
                field: "len",
                value: len,
                align: ps,
            });
        }
        let image_end = image_offset
            .checked_add(len)
            .ok_or(Error::RamPieceOutOfBounds {
                image_offset,
                len,
                ram_bytes: self.inner.ram_bytes,
            })?;
        if image_end > self.inner.ram_bytes {
            return Err(Error::RamPieceOutOfBounds {
                image_offset,
                len,
                ram_bytes: self.inner.ram_bytes,
            });
        }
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
        let image_end = image_offset
            .checked_add(len)
            .ok_or(Error::RamPieceOutOfBounds {
                image_offset,
                len,
                ram_bytes: self.inner.ram_bytes,
            })?;
        if image_end > self.inner.ram_bytes {
            return Err(Error::RamPieceOutOfBounds {
                image_offset,
                len,
                ram_bytes: self.inner.ram_bytes,
            });
        }

        let missing_only = *phase == Phase::Watching;
        if missing_only {
            let ps = self.inner.page_size;
            if !image_offset.is_multiple_of(ps) {
                return Err(Error::RamPieceNotAligned {
                    field: "image_offset",
                    value: image_offset,
                    align: ps,
                });
            }
            if !len.is_multiple_of(ps) {
                return Err(Error::RamPieceNotAligned {
                    field: "len",
                    value: len,
                    align: ps,
                });
            }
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
        if len == 0 {
            return Err(Error::RamPieceEmpty);
        }
        if !image_offset.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "image_offset",
                value: image_offset,
                align: page_size,
            });
        }
        if !len.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "len",
                value: len,
                align: page_size,
            });
        }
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
        if piece.len == 0 {
            return Err(Error::RamPieceEmpty);
        }
        if !piece.image_offset.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "image_offset",
                value: piece.image_offset,
                align: page_size,
            });
        }
        if !piece.file_offset.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "file_offset",
                value: piece.file_offset,
                align: page_size,
            });
        }
        if !piece.len.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "len",
                value: piece.len,
                align: page_size,
            });
        }
        let image_end =
            piece
                .image_offset
                .checked_add(piece.len)
                .ok_or(Error::RamPieceOutOfBounds {
                    image_offset: piece.image_offset,
                    len: piece.len,
                    ram_bytes,
                })?;
        if image_end > ram_bytes {
            return Err(Error::RamPieceOutOfBounds {
                image_offset: piece.image_offset,
                len: piece.len,
                ram_bytes,
            });
        }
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
mod tests {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::fs::{self, File};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};

    use super::*;

    const PS: u64 = 4096;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-ram-image-{tag}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_sparse_file(dir: &TempDir, name: &str, len: u64) -> File {
        let path = dir.path().join(name);
        let file = File::create(&path).expect("create file");
        file.set_len(len).expect("set_len");
        File::open(&path).expect("open file")
    }

    #[test]
    fn translate_and_plan_split_across_x86_64_region_boundary() {
        let low = 0xd000_0000u64;
        let high = 0x20_0000u64;
        let regions = [(GuestAddress(0), low), (GuestAddress(0x1_0000_0000), high)];
        let total = low + high;

        let tmp = TempDir::new("split");
        let f = make_sparse_file(&tmp, "img.bin", total);

        // Whole-image piece splits into both regions.
        let planned = plan_ram_pieces(
            &regions,
            &[RamPiece {
                image_offset: 0,
                file: f.as_fd(),
                file_offset: 0,
                len: total,
            }],
            PS,
        )
        .expect("plan whole image");
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].region_index, 0);
        assert_eq!(planned[0].region_offset, 0);
        assert_eq!(planned[0].file_offset, 0);
        assert_eq!(planned[0].len, low);
        assert_eq!(planned[1].region_index, 1);
        assert_eq!(planned[1].region_offset, 0);
        assert_eq!(planned[1].file_offset, low);
        assert_eq!(planned[1].len, high);

        // Piece crossing the boundary advances file_offset into region 1.
        let cross = plan_ram_pieces(
            &regions,
            &[RamPiece {
                image_offset: low - PS,
                file: f.as_fd(),
                file_offset: 3 * PS,
                len: 4 * PS,
            }],
            PS,
        )
        .expect("plan cross boundary");
        assert_eq!(cross.len(), 2);
        assert_eq!(cross[0].region_index, 0);
        assert_eq!(cross[0].region_offset, low - PS);
        assert_eq!(cross[0].file_offset, 3 * PS);
        assert_eq!(cross[0].len, PS);
        assert_eq!(cross[1].region_index, 1);
        assert_eq!(cross[1].region_offset, 0);
        assert_eq!(cross[1].file_offset, 4 * PS);
        assert_eq!(cross[1].len, 3 * PS);

        // Empty piece list is valid (all-zero image).
        assert!(
            plan_ram_pieces(&regions, &[], PS)
                .expect("empty")
                .is_empty()
        );

        // Adjacent non-overlapping pieces in reverse order succeed.
        let adj = plan_ram_pieces(
            &regions,
            &[
                RamPiece {
                    image_offset: 2 * PS,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS,
                },
                RamPiece {
                    image_offset: PS,
                    file: f.as_fd(),
                    file_offset: PS,
                    len: PS,
                },
            ],
            PS,
        )
        .expect("adjacent pieces");
        assert_eq!(adj.len(), 2);
    }

    #[test]
    fn plan_ram_pieces_refuses_every_invalid_case() {
        let regions = [(GuestAddress(0), 8 * PS)];
        let tmp = TempDir::new("refusals");
        let f = make_sparse_file(&tmp, "small.bin", 4 * PS);
        let dir = File::open(tmp.path()).expect("open dir");

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: 0,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceEmpty)
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 1,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 512,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "file_offset",
                value: 512,
                align: PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS + 1,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "len",
                value: PS + 1,
                align: PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 6 * PS,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: 3 * PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: 6 * PS,
                len: 3 * PS,
                ram_bytes: 8 * PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: u64::MAX - PS + 1,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: u64::MAX - PS + 1,
                len: PS,
                ram_bytes: 8 * PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[
                    RamPiece {
                        image_offset: 2 * PS,
                        file: f.as_fd(),
                        file_offset: 0,
                        len: 2 * PS,
                    },
                    RamPiece {
                        image_offset: PS,
                        file: f.as_fd(),
                        file_offset: 0,
                        len: 2 * PS,
                    },
                ],
                PS,
            )
            .err(),
            Some(Error::RamPieceOverlap)
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 2 * PS,
                    len: 3 * PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceFileTooShort {
                file_offset: 2 * PS,
                len: 3 * PS,
                file_len: 4 * PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: dir.as_fd(),
                    file_offset: 0,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotRegularFile)
        );
    }

    #[test]
    fn plan_missing_ranges_merges_splits_and_refuses_invalid() {
        let low = 8 * PS;
        let high = 8 * PS;
        let regions = [(GuestAddress(0), low), (GuestAddress(0x1_0000_0000), high)];

        // Empty list produces no watches.
        let empty = plan_missing_ranges(&regions, &[], PS).expect("empty missing");
        assert!(empty.merged_image_ranges.is_empty());
        assert!(empty.per_region.is_empty());

        // Adjacent ranges in unsorted order merge and split across the region boundary.
        let planned = plan_missing_ranges(
            &regions,
            &[(low, 2 * PS), (low - 2 * PS, 2 * PS), (PS, PS)],
            PS,
        )
        .expect("plan missing");
        assert_eq!(
            planned.merged_image_ranges,
            vec![(PS, 2 * PS), (low - 2 * PS, low + 2 * PS)]
        );
        assert_eq!(planned.per_region.len(), 2);
        assert_eq!(planned.per_region[0].region_index, 0);
        assert_eq!(planned.per_region[0].image_base, 0);
        assert_eq!(
            planned.per_region[0].ranges,
            vec![(PS, PS), (low - 2 * PS, 2 * PS)]
        );
        assert_eq!(planned.per_region[1].region_index, 1);
        assert_eq!(planned.per_region[1].image_base, low);
        assert_eq!(planned.per_region[1].ranges, vec![(0, 2 * PS)]);

        // Refusals: empty, misaligned offset/len, out of bounds, overflow, overlap.
        assert_eq!(
            plan_missing_ranges(&regions, &[(0, 0)], PS).err(),
            Some(Error::RamPieceEmpty)
        );
        assert_eq!(
            plan_missing_ranges(&regions, &[(1, PS)], PS).err(),
            Some(Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: PS,
            })
        );
        assert_eq!(
            plan_missing_ranges(&regions, &[(0, PS + 1)], PS).err(),
            Some(Error::RamPieceNotAligned {
                field: "len",
                value: PS + 1,
                align: PS,
            })
        );
        assert_eq!(
            plan_missing_ranges(&regions, &[(low + high - PS, 2 * PS)], PS).err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: low + high - PS,
                len: 2 * PS,
                ram_bytes: low + high,
            })
        );
        assert_eq!(
            plan_missing_ranges(&regions, &[(u64::MAX - PS + 1, PS)], PS).err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: u64::MAX - PS + 1,
                len: PS,
                ram_bytes: low + high,
            })
        );
        assert_eq!(
            plan_missing_ranges(&regions, &[(2 * PS, 2 * PS), (3 * PS, 2 * PS)], PS).err(),
            Some(Error::RamPieceOverlap)
        );
    }

    #[test]
    fn ram_image_two_regions_cross_boundary_and_phase_switch() {
        use rvisor_kernel_core::PlatformError;
        use rvisor_kernel_platform::dirty_page_bytes;

        let ps = dirty_page_bytes();
        let ps_usize = ps as usize;
        let region_len = 8 * ps;
        let tmp = TempDir::new("ram-image-two-regions");

        // Backing file with distinct per-page bytes across 6 pages.
        let mut file_bytes = vec![0u8; 6 * ps_usize];
        for p in 0..6usize {
            let fill = 0x40u8.wrapping_add(p as u8);
            file_bytes[p * ps_usize..(p + 1) * ps_usize].fill(fill);
            file_bytes[p * ps_usize..p * ps_usize + 8]
                .copy_from_slice(&(0xa000_0000_0000_0000u64 + p as u64).to_le_bytes());
        }
        let img_path = tmp.path().join("backing.bin");
        fs::write(&img_path, &file_bytes).expect("write backing");
        let file = File::open(&img_path).expect("open backing");

        // 1. Inside `prepare`: unaligned `fill` and `map_piece` crossing the region boundary.
        let ram0 = Arc::new(GuestRam::reserve(region_len).expect("reserve r0"));
        let ram1 = Arc::new(GuestRam::reserve(region_len).expect("reserve r1"));
        let regions = [
            (GuestAddress(0), Arc::clone(&ram0)),
            (GuestAddress(0x1_0000_0000), Arc::clone(&ram1)),
        ];
        let handle = RamImage::new(&regions, ps, vec![(6 * ps, 10 * ps)]).expect("RamImage::new");
        assert_eq!(handle.host_page_size(), ps);

        // `map_piece` across the boundary at `region_len`: 2 pages in r0, 2 pages in r1.
        handle
            .map_piece(region_len - 2 * ps, file.as_fd(), ps, 4 * ps)
            .expect("prepare cross-region map_piece");
        let mut got0 = vec![0u8; 2 * ps_usize];
        let mut got1 = vec![0u8; 2 * ps_usize];
        ram0.read(region_len - 2 * ps, &mut got0).expect("read r0");
        ram1.read(0, &mut got1).expect("read r1");
        assert_eq!(got0.as_slice(), &file_bytes[ps_usize..3 * ps_usize]);
        assert_eq!(got1.as_slice(), &file_bytes[3 * ps_usize..5 * ps_usize]);

        // Unaligned `fill` crossing the boundary inside `prepare`.
        let payload: Vec<u8> = (0..37u8).map(|i| 0x80u8.wrapping_add(i)).collect();
        handle
            .fill(region_len - 13, &payload)
            .expect("prepare unaligned cross-region fill");
        let mut tail0 = [0u8; 13];
        let mut head1 = [0u8; 24];
        ram0.read(region_len - 13, &mut tail0).expect("read tail0");
        ram1.read(0, &mut head1).expect("read head1");
        assert_eq!(&tail0, &payload[..13]);
        assert_eq!(&head1, &payload[13..]);

        // 2. After `prepare`: refusals outside missing and unaligned `fill`, then watched supply
        // crossing the boundary via both `fill` and `map_piece`.
        let ram0 = Arc::new(GuestRam::reserve(region_len).expect("reserve r0 watch"));
        let ram1 = Arc::new(GuestRam::reserve(region_len).expect("reserve r1 watch"));
        let regions = [
            (GuestAddress(0), Arc::clone(&ram0)),
            (GuestAddress(0x1_0000_0000), Arc::clone(&ram1)),
        ];
        let handle = RamImage::new(&regions, ps, vec![(6 * ps, 10 * ps)]).expect("RamImage::new");
        let sentinel = [0x22u8; 16];
        handle
            .fill(ps + 5, &sentinel)
            .expect("prepare sentinel fill");
        handle.start_watching();

        // Outside missing (both wholly outside and straddling) is refused and changes nothing.
        assert_eq!(
            handle.fill(ps, &vec![0xeeu8; ps_usize]),
            Err(Error::RamPieceOutsideMissing {
                image_offset: ps,
                len: ps,
            })
        );
        assert_eq!(
            handle.fill(5 * ps, &vec![0xeeu8; 2 * ps_usize]),
            Err(Error::RamPieceOutsideMissing {
                image_offset: 5 * ps,
                len: 2 * ps,
            })
        );
        assert_eq!(
            handle.map_piece(ps, file.as_fd(), 0, ps),
            Err(Error::RamPieceOutsideMissing {
                image_offset: ps,
                len: ps,
            })
        );
        assert_eq!(
            handle.map_piece(9 * ps, file.as_fd(), 0, 2 * ps),
            Err(Error::RamPieceOutsideMissing {
                image_offset: 9 * ps,
                len: 2 * ps,
            })
        );
        // Unaligned `fill` inside missing is refused, never rounded.
        assert_eq!(
            handle.fill(6 * ps + 1, &vec![0xeeu8; ps_usize]),
            Err(Error::RamPieceNotAligned {
                field: "image_offset",
                value: 6 * ps + 1,
                align: ps,
            })
        );
        assert_eq!(
            handle.fill(6 * ps, &[0xeeu8; 17]),
            Err(Error::RamPieceNotAligned {
                field: "len",
                value: 17,
                align: ps,
            })
        );
        let mut check_sentinel = [0u8; 16];
        ram0.read(ps + 5, &mut check_sentinel)
            .expect("read sentinel");
        assert_eq!(check_sentinel, sentinel);

        // Attach watches on both regions and supply cross-boundary missing pages by `fill` and
        // `map_piece`.
        let w0 = match ram0.watch_missing(&[(6 * ps, 2 * ps)], |_, _| Ok(())) {
            Ok(w) => w,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping userfaultfd cross-region supply check: unsupported");
                return;
            }
            Err(err) => panic!("unexpected watch_missing error on r0: {err:?}"),
        };
        let w1 = ram1
            .watch_missing(&[(0, 2 * ps)], |_, _| Ok(()))
            .expect("watch_missing r1");

        // Supply the middle 2 pages (one in r0, one in r1) by `fill`.
        let fill_span: Vec<u8> = (0..2 * ps_usize)
            .map(|i| (i.wrapping_mul(13).wrapping_add(7)) as u8)
            .collect();
        handle
            .fill(7 * ps, &fill_span)
            .expect("post-prepare cross-region fill");
        let mut r0_page7 = vec![0u8; ps_usize];
        let mut r1_page0 = vec![0u8; ps_usize];
        ram0.read(7 * ps, &mut r0_page7).expect("read r0 page 7");
        ram1.read(0, &mut r1_page0).expect("read r1 page 0");
        assert_eq!(r0_page7.as_slice(), &fill_span[..ps_usize]);
        assert_eq!(r1_page0.as_slice(), &fill_span[ps_usize..]);

        // Supply the full 4-page cross-region range by `map_piece`: already-filled middle 2 pages
        // stay untouched, outer 2 pages (r0 page 6, r1 page 1) take file bytes.
        handle
            .map_piece(6 * ps, file.as_fd(), ps, 4 * ps)
            .expect("post-prepare cross-region map_piece");
        let mut r0_page6 = vec![0u8; ps_usize];
        let mut r1_page1 = vec![0u8; ps_usize];
        ram0.read(6 * ps, &mut r0_page6).expect("read r0 page 6");
        ram0.read(7 * ps, &mut r0_page7).expect("re-read r0 page 7");
        ram1.read(0, &mut r1_page0).expect("re-read r1 page 0");
        ram1.read(ps, &mut r1_page1).expect("read r1 page 1");
        assert_eq!(r0_page6.as_slice(), &file_bytes[ps_usize..2 * ps_usize]);
        assert_eq!(r0_page7.as_slice(), &fill_span[..ps_usize]);
        assert_eq!(r1_page0.as_slice(), &fill_span[ps_usize..]);
        assert_eq!(r1_page1.as_slice(), &file_bytes[4 * ps_usize..5 * ps_usize]);

        w0.stop().expect("stop w0");
        w1.stop().expect("stop w1");
    }

    /// A change of phase waits for a call in flight, and a closed handle places nothing.
    #[test]
    fn close_waits_for_a_call_in_flight_and_then_everything_is_refused() {
        use std::time::{Duration, Instant};

        use rvisor_kernel_platform::dirty_page_bytes;

        let ps = dirty_page_bytes();
        let ps_usize = ps as usize;
        let len = 32 * 1024 * 1024u64;
        let tmp = TempDir::new("ram-image-close");
        let file = make_sparse_file(&tmp, "piece.bin", ps);

        let mut in_flight = 0;
        for _ in 0..8 {
            let ram = Arc::new(GuestRam::reserve(len).expect("reserve"));
            let handle = RamImage::new(&[(GuestAddress(0), Arc::clone(&ram))], ps, Vec::new())
                .expect("RamImage::new");
            let bytes = vec![0x5au8; len as usize];
            let filler = {
                let handle = handle.clone();
                std::thread::spawn(move || handle.fill(0, &bytes))
            };
            // Close once the copy has begun, so that it is in flight.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut first = [0u8; 1];
            while first[0] == 0 && !filler.is_finished() && Instant::now() < deadline {
                ram.read(0, &mut first).expect("read first byte");
                std::hint::spin_loop();
            }
            let finished_before_close = filler.is_finished();
            handle.close();

            let mut last = vec![0u8; ps_usize];
            ram.read(len - ps, &mut last).expect("read last page");
            match filler.join().expect("filler thread") {
                Ok(()) => {
                    assert!(
                        last.iter().all(|&b| b == 0x5a),
                        "close returned while a fill was still copying"
                    );
                    if !finished_before_close {
                        in_flight += 1;
                    }
                }
                Err(Error::RamImageClosed) => {
                    assert!(last.iter().all(|&b| b == 0), "a refused fill placed bytes");
                }
                Err(other) => panic!("unexpected fill result: {other:?}"),
            }

            assert_eq!(handle.fill(0, &[1]), Err(Error::RamImageClosed));
            assert_eq!(
                handle.fill(ps, &vec![2u8; ps_usize]),
                Err(Error::RamImageClosed)
            );
            assert_eq!(
                handle.map_piece(0, file.as_fd(), 0, ps),
                Err(Error::RamImageClosed)
            );
            assert_eq!(
                handle.map_piece(1, file.as_fd(), 0, 0),
                Err(Error::RamImageClosed)
            );
            let mut page0 = vec![0u8; ps_usize];
            let mut page1 = vec![0u8; ps_usize];
            ram.read(0, &mut page0).expect("read page 0");
            ram.read(ps, &mut page1).expect("read page 1");
            assert_eq!(page0, last, "a closed handle changed page 0");
            assert_eq!(page1, last, "a closed handle changed page 1");
        }
        assert!(
            in_flight > 0,
            "no fill was in flight at any close in 8 tries"
        );
    }

    /// The handle places nothing while its watches are made, serves only the missing ranges
    /// once they exist, and places nothing after its owner is dropped or the making failed.
    #[test]
    fn the_owner_closes_the_handle_around_its_watches() {
        use rvisor_kernel_platform::dirty_page_bytes;

        let ps = dirty_page_bytes();
        let page = vec![0x33u8; ps as usize];
        let tmp = TempDir::new("ram-image-owner");
        let file = make_sparse_file(&tmp, "piece.bin", ps);
        let new_handle = || {
            let ram = Arc::new(GuestRam::reserve(8 * ps).expect("reserve"));
            let handle = RamImage::new(
                &[(GuestAddress(0), Arc::clone(&ram))],
                ps,
                vec![(2 * ps, 4 * ps)],
            )
            .expect("RamImage::new");
            (ram, handle)
        };
        let assert_closed = |handle: &RamImage| {
            for off in [0, 2 * ps] {
                assert_eq!(handle.fill(off, &page), Err(Error::RamImageClosed));
                assert_eq!(
                    handle.map_piece(off, file.as_fd(), 0, ps),
                    Err(Error::RamImageClosed)
                );
            }
        };

        let (ram, handle) = new_handle();
        let mut owner = WatchedImage::new(handle.clone());
        handle.fill(1, &[7]).expect("fill inside prepare");
        owner
            .watch(|| {
                assert_closed(&handle);
                Ok(Vec::new())
            })
            .expect("watch");
        assert_eq!(
            handle.fill(0, &page),
            Err(Error::RamPieceOutsideMissing {
                image_offset: 0,
                len: ps,
            })
        );
        drop(owner);
        assert_closed(&handle);
        drop(ram);

        let (_ram, handle) = new_handle();
        let mut owner = WatchedImage::new(handle.clone());
        assert_eq!(
            owner.watch(|| Err(Error::RamPieceEmpty)),
            Err(Error::RamPieceEmpty)
        );
        assert_closed(&handle);
        drop(owner);
        assert_closed(&handle);

        let (_ram, handle) = new_handle();
        drop(WatchedImage::new(handle.clone()));
        assert_closed(&handle);

        // The handle does not keep the memory: with the memory gone a handle that was never
        // closed places nothing either.
        let (ram, handle) = new_handle();
        drop(ram);
        assert_closed(&handle);
    }

    /// The owner closes the handle before its watches end: what a resolver holds is dropped as
    /// its watch ends, and a call made from there already finds the handle closed.
    #[test]
    fn the_owner_closes_the_handle_before_its_watches_end() {
        use std::sync::Mutex;

        use rvisor_kernel_core::PlatformError;
        use rvisor_kernel_platform::dirty_page_bytes;

        type Seen = Arc<Mutex<Option<Result<(), Error>>>>;
        struct FillOnDrop(RamImage, u64, Seen);
        impl Drop for FillOnDrop {
            fn drop(&mut self) {
                let page = vec![0x44u8; self.1 as usize];
                *self.2.lock().expect("seen lock") = Some(self.0.fill(2 * self.1, &page));
            }
        }

        let ps = dirty_page_bytes();
        let ram = Arc::new(GuestRam::reserve(8 * ps).expect("reserve"));
        let handle = RamImage::new(
            &[(GuestAddress(0), Arc::clone(&ram))],
            ps,
            vec![(2 * ps, 4 * ps)],
        )
        .expect("RamImage::new");
        let seen: Seen = Arc::new(Mutex::new(None));
        let held = FillOnDrop(handle.clone(), ps, Arc::clone(&seen));
        let mut owner = WatchedImage::new(handle);
        let watched = owner.watch(|| {
            let watch = ram
                .watch_missing(&[(2 * ps, 2 * ps)], move |_, _| {
                    let _held = &held;
                    Ok(())
                })
                .map_err(Error::Platform)?;
            Ok(vec![watch])
        });
        if watched == Err(Error::Platform(PlatformError::Unsupported)) {
            eprintln!("skipping: userfaultfd unsupported");
            return;
        }
        watched.expect("watch");
        assert_eq!(*seen.lock().expect("seen lock"), None);
        drop(owner);
        assert_eq!(
            *seen.lock().expect("seen lock"),
            Some(Err(Error::RamImageClosed))
        );
    }
}
