//! Guest physical address space composed of non-overlapping [`GuestRam`] regions.

use core::sync::atomic::Ordering;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use rvisor_kernel_platform::GuestRam;

use crate::error::Error;
use crate::ram_image::RegionPiece;

/// A guest physical address.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct GuestAddress(pub u64);

impl GuestAddress {
    /// Returns the raw 64-bit guest physical address.
    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Adds `offset` to this address, returning `None` on overflow.
    #[inline]
    pub const fn checked_add(self, offset: u64) -> Option<Self> {
        match self.0.checked_add(offset) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Returns `true` if this address is a multiple of `align` (with `align != 0`).
    #[inline]
    pub const fn is_aligned(self, align: u64) -> bool {
        align != 0 && self.0.is_multiple_of(align)
    }
}

struct Region {
    base: u64,
    end: u64,
    ram: Arc<GuestRam>,
}

/// Guest physical memory map backed by a sorted, non-overlapping list of [`GuestRam`] regions.
///
/// Every access must lie wholly inside a single region; accesses spanning two regions (even
/// adjacent ones) or falling outside all regions return an error.
///
/// Device regions are memory a device gives the guest. An access finds them like RAM, so a
/// virtqueue buffer may lie in one; the RAM image (save, restore, populate) leaves them out.
pub struct GuestMemory {
    regions: Vec<Region>,
    device_regions: Vec<Region>,
}

fn region_at(regions: &[Region], addr: u64) -> Option<&Region> {
    let idx = regions.partition_point(|r| r.base <= addr);
    let region = regions.get(idx.checked_sub(1)?)?;
    (addr < region.end).then_some(region)
}

impl GuestMemory {
    /// Builds a guest physical memory map from `(base, ram)` regions.
    ///
    /// Regions may be supplied in any order. Refuses zero-length regions, regions whose
    /// `base + len` overflows `u64`, and overlapping regions.
    pub fn new<I>(regions: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = (GuestAddress, Arc<GuestRam>)>,
    {
        let mut sorted = Vec::new();
        for (base, ram) in regions {
            let len = ram.len();
            if len == 0 {
                return Err(Error::ZeroLengthRegion);
            }
            let end = base.0.checked_add(len).ok_or(Error::RegionOverflow)?;
            sorted.push(Region {
                base: base.0,
                end,
                ram,
            });
        }
        sorted.sort_by_key(|r| r.base);
        for pair in sorted.windows(2) {
            if let [first, second] = pair
                && first.end > second.base
            {
                return Err(Error::OverlappingRegions);
            }
        }
        Ok(Self {
            regions: sorted,
            device_regions: Vec::new(),
        })
    }

    /// Adds a device region at `base`. Refuses one that is empty, overflows `u64`, or overlaps
    /// RAM or another device region.
    pub fn add_device_region(
        &mut self,
        base: GuestAddress,
        ram: Arc<GuestRam>,
    ) -> Result<(), Error> {
        let len = ram.len();
        if len == 0 {
            return Err(Error::ZeroLengthRegion);
        }
        let end = base.0.checked_add(len).ok_or(Error::RegionOverflow)?;
        let overlaps = |r: &Region| base.0 < r.end && r.base < end;
        if self
            .regions
            .iter()
            .chain(&self.device_regions)
            .any(overlaps)
        {
            return Err(Error::OverlappingRegions);
        }
        self.device_regions.push(Region {
            base: base.0,
            end,
            ram,
        });
        self.device_regions.sort_by_key(|r| r.base);
        Ok(())
    }

    /// The memory of the `index`th device region, in ascending address order.
    pub(crate) fn device_region(&self, index: usize) -> Option<&GuestRam> {
        self.device_regions.get(index).map(|r| &*r.ram)
    }

    /// Returns the number of configured guest RAM regions.
    #[inline]
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    pub(crate) fn region_rams(&self) -> Vec<(GuestAddress, Arc<GuestRam>)> {
        self.regions
            .iter()
            .map(|r| (GuestAddress(r.base), Arc::clone(&r.ram)))
            .collect()
    }

    pub(crate) fn region_layout(&self) -> Vec<(GuestAddress, u64)> {
        self.regions
            .iter()
            .map(|r| (GuestAddress(r.base), r.end - r.base))
            .collect()
    }

    pub(crate) fn accessible_regions(&self) -> Vec<(GuestAddress, u64)> {
        let mut out = Vec::with_capacity(self.regions.len() + self.device_regions.len());
        for r in &self.regions {
            out.push((GuestAddress(r.base), r.end - r.base));
        }
        for r in &self.device_regions {
            out.push((GuestAddress(r.base), r.end - r.base));
        }
        out
    }

    /// Returns `true` when every guest RAM region is a private anonymous reservation supporting
    /// [`GuestRam::reset_to_zero`] and zero-copy [`GuestRam::map_piece`].
    pub(crate) fn all_reserved(&self) -> bool {
        self.regions.iter().all(|r| r.ram.is_reserved())
    }

    /// Atomically resets every reserved guest RAM region to zero and privately maps `pieces`.
    pub(crate) fn reset_and_map_pieces(&self, pieces: &[RegionPiece<'_>]) -> Result<(), Error> {
        for region in &self.regions {
            region.ram.reset_to_zero().map_err(Error::Platform)?;
        }
        for piece in pieces {
            let region = self
                .regions
                .get(piece.region_index)
                .ok_or(Error::SnapshotMalformed("RAM piece region out of bounds"))?;
            region
                .ram
                .map_piece(
                    piece.region_offset,
                    piece.file,
                    piece.file_offset,
                    piece.len,
                )
                .map_err(Error::Platform)?;
        }
        Ok(())
    }

    /// Overwrites every guest RAM region from sorted, non-overlapping `pieces`, zeroing all
    /// uncovered gaps. Used for in-place rollback of cold-booted (`MAP_SHARED`) guest RAM.
    pub(crate) fn fill_all_from_pieces(&self, pieces: &[RegionPiece<'_>]) -> Result<(), Error> {
        const CHUNK_BYTES: usize = 64 * 1024;
        let zeros = vec![0u8; CHUNK_BYTES];
        let mut buf = vec![0u8; CHUNK_BYTES];

        for (region_idx, region) in self.regions.iter().enumerate() {
            let region_len = region.ram.len();
            let mut region_pieces: Vec<&RegionPiece<'_>> = pieces
                .iter()
                .filter(|p| p.region_index == region_idx)
                .collect();
            region_pieces.sort_by_key(|p| p.region_offset);

            let mut cursor = 0u64;
            let zero_gap = |from: u64, to: u64| -> Result<(), Error> {
                let mut at = from;
                while at < to {
                    let take = usize::try_from(to - at)
                        .unwrap_or(CHUNK_BYTES)
                        .min(CHUNK_BYTES);
                    region
                        .ram
                        .write(at, &zeros[..take])
                        .map_err(Error::Platform)?;
                    at += take as u64;
                }
                Ok(())
            };

            for piece in region_pieces {
                if piece.region_offset > cursor {
                    zero_gap(cursor, piece.region_offset)?;
                }
                let file = File::from(
                    piece
                        .file
                        .try_clone_to_owned()
                        .map_err(|e| Error::Io(e.kind()))?,
                );
                let mut done = 0u64;
                while done < piece.len {
                    let take = usize::try_from(piece.len - done)
                        .unwrap_or(CHUNK_BYTES)
                        .min(CHUNK_BYTES);
                    file.read_exact_at(&mut buf[..take], piece.file_offset + done)
                        .map_err(|e| Error::Io(e.kind()))?;
                    region
                        .ram
                        .write(piece.region_offset + done, &buf[..take])
                        .map_err(Error::Platform)?;
                    done += take as u64;
                }
                cursor = piece.region_offset + piece.len;
            }
            if cursor < region_len {
                zero_gap(cursor, region_len)?;
            }
        }
        Ok(())
    }

    fn find_region(&self, addr: GuestAddress, len: u64) -> Result<(&Region, u64), Error> {
        let end = addr
            .0
            .checked_add(len)
            .ok_or(Error::AddressOverflow { addr: addr.0, len })?;
        let region = region_at(&self.regions, addr.0)
            .or_else(|| region_at(&self.device_regions, addr.0))
            .ok_or(Error::OutOfRange { addr: addr.0, len })?;
        if end > region.end {
            return Err(Error::OutOfRange { addr: addr.0, len });
        }
        let offset = addr
            .0
            .checked_sub(region.base)
            .ok_or(Error::OutOfRange { addr: addr.0, len })?;
        Ok((region, offset))
    }

    fn find_aligned_region(&self, addr: GuestAddress, width: u64) -> Result<(&Region, u64), Error> {
        if !addr.0.is_multiple_of(width) {
            return Err(Error::UnalignedAccess {
                addr: addr.0,
                align: width,
            });
        }
        let (region, offset) = self.find_region(addr, width)?;
        if !offset.is_multiple_of(width) {
            return Err(Error::UnalignedAccess {
                addr: addr.0,
                align: width,
            });
        }
        Ok((region, offset))
    }

    /// Validates that `[addr, addr + len)` lies wholly inside one guest RAM region without
    /// reading it.
    pub fn check_range(&self, addr: GuestAddress, len: u64) -> Result<(), Error> {
        self.find_region(addr, len).map(|_| ())
    }

    /// Copies `out.len()` bytes starting at `addr` out of guest RAM.
    pub fn read(&self, addr: GuestAddress, out: &mut [u8]) -> Result<(), Error> {
        let len = u64::try_from(out.len()).map_err(|_| Error::AddressOverflow {
            addr: addr.0,
            len: u64::MAX,
        })?;
        let (region, offset) = self.find_region(addr, len)?;
        region.ram.read(offset, out).map_err(Error::Platform)
    }

    /// Copies `data` into guest RAM starting at `addr`.
    pub fn write(&self, addr: GuestAddress, data: &[u8]) -> Result<(), Error> {
        let len = u64::try_from(data.len()).map_err(|_| Error::AddressOverflow {
            addr: addr.0,
            len: u64::MAX,
        })?;
        let (region, offset) = self.find_region(addr, len)?;
        region.ram.write(offset, data).map_err(Error::Platform)
    }

    /// Atomically loads a little-endian `u16` from `addr`.
    pub fn load_u16(&self, addr: GuestAddress, order: Ordering) -> Result<u16, Error> {
        check_load_ordering(order)?;
        let (region, offset) = self.find_aligned_region(addr, 2)?;
        region.ram.load_u16(offset, order).map_err(Error::Platform)
    }

    /// Atomically stores a little-endian `u16` at `addr`.
    pub fn store_u16(&self, addr: GuestAddress, value: u16, order: Ordering) -> Result<(), Error> {
        check_store_ordering(order)?;
        let (region, offset) = self.find_aligned_region(addr, 2)?;
        region
            .ram
            .store_u16(offset, value, order)
            .map_err(Error::Platform)
    }

    /// Atomically loads a little-endian `u32` from `addr`.
    pub fn load_u32(&self, addr: GuestAddress, order: Ordering) -> Result<u32, Error> {
        check_load_ordering(order)?;
        let (region, offset) = self.find_aligned_region(addr, 4)?;
        region.ram.load_u32(offset, order).map_err(Error::Platform)
    }

    /// Atomically stores a little-endian `u32` at `addr`.
    pub fn store_u32(&self, addr: GuestAddress, value: u32, order: Ordering) -> Result<(), Error> {
        check_store_ordering(order)?;
        let (region, offset) = self.find_aligned_region(addr, 4)?;
        region
            .ram
            .store_u32(offset, value, order)
            .map_err(Error::Platform)
    }

    /// Atomically loads a little-endian `u64` from `addr`.
    pub fn load_u64(&self, addr: GuestAddress, order: Ordering) -> Result<u64, Error> {
        check_load_ordering(order)?;
        let (region, offset) = self.find_aligned_region(addr, 8)?;
        region.ram.load_u64(offset, order).map_err(Error::Platform)
    }

    /// Atomically stores a little-endian `u64` at `addr`.
    pub fn store_u64(&self, addr: GuestAddress, value: u64, order: Ordering) -> Result<(), Error> {
        check_store_ordering(order)?;
        let (region, offset) = self.find_aligned_region(addr, 8)?;
        region
            .ram
            .store_u64(offset, value, order)
            .map_err(Error::Platform)
    }

    /// Populates host page-table entries for `[image_offset, image_offset + len)`
    /// in raw image order for read access without triggering copy-on-write.
    pub(crate) fn populate_image_range(
        &self,
        image_offset: u64,
        len: u64,
        page_size: u64,
    ) -> Result<(), Error> {
        if page_size == 0 || !image_offset.is_multiple_of(page_size) {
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
        let layout: Vec<(GuestAddress, u64)> = self
            .regions
            .iter()
            .map(|r| (GuestAddress(r.base), r.end - r.base))
            .collect();
        let ranges = crate::ram_image::translate_image_range(&layout, image_offset, len)?;
        for range in ranges {
            if let Some(region) = self.regions.get(range.region_index) {
                region
                    .ram
                    .populate_read(range.region_offset, range.len)
                    .map_err(Error::Platform)?;
            }
        }
        Ok(())
    }

    /// Streams every byte of every region to `out` in ascending guest physical address order.
    pub(crate) fn copy_all_to(&self, out: &mut dyn Write) -> Result<(), Error> {
        const CHUNK_BYTES: usize = 64 * 1024;
        let mut buf = vec![0u8; CHUNK_BYTES];
        for region in &self.regions {
            let len = region.ram.len();
            let mut offset = 0u64;
            while offset < len {
                let take = usize::try_from(len - offset)
                    .unwrap_or(CHUNK_BYTES)
                    .min(CHUNK_BYTES);
                let Some(slice) = buf.get_mut(..take) else {
                    return Err(Error::SnapshotMalformed("RAM copy chunk out of bounds"));
                };
                region.ram.read(offset, slice).map_err(Error::Platform)?;
                out.write_all(slice).map_err(|e| Error::Io(e.kind()))?;
                offset += take as u64;
            }
        }
        Ok(())
    }

    /// Fills every region from `input` in ascending guest physical address order.
    ///
    /// When `assume_zeroed` is `true`, all-zero 4 KiB pages are not written so freshly allocated
    /// anonymous backing stays untouched.
    pub(crate) fn fill_all_from(
        &self,
        input: &mut dyn Read,
        assume_zeroed: bool,
    ) -> Result<(), Error> {
        const CHUNK_BYTES: usize = 64 * 1024;
        const SKIP_PAGE_BYTES: usize = 4096;
        let mut buf = vec![0u8; CHUNK_BYTES];
        for region in &self.regions {
            let len = region.ram.len();
            let mut offset = 0u64;
            while offset < len {
                let take = usize::try_from(len - offset)
                    .unwrap_or(CHUNK_BYTES)
                    .min(CHUNK_BYTES);
                let Some(slice) = buf.get_mut(..take) else {
                    return Err(Error::SnapshotMalformed("RAM restore chunk out of bounds"));
                };
                input.read_exact(slice).map_err(|e| Error::Io(e.kind()))?;
                if assume_zeroed {
                    let mut pos = 0usize;
                    while pos < slice.len() {
                        let end = (pos + SKIP_PAGE_BYTES).min(slice.len());
                        let Some(sub) = slice.get(pos..end) else {
                            return Err(Error::SnapshotMalformed("RAM restore page out of bounds"));
                        };
                        if !is_all_zero(sub) {
                            region
                                .ram
                                .write(offset + pos as u64, sub)
                                .map_err(Error::Platform)?;
                        }
                        pos = end;
                    }
                } else {
                    region.ram.write(offset, slice).map_err(Error::Platform)?;
                }
                offset += take as u64;
            }
        }
        Ok(())
    }
}

pub(crate) fn is_all_zero(bytes: &[u8]) -> bool {
    let (chunks, rem) = bytes.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0) && rem.iter().all(|&b| b == 0)
}

#[inline]
fn check_load_ordering(order: Ordering) -> Result<(), Error> {
    match order {
        Ordering::Relaxed | Ordering::Acquire | Ordering::SeqCst => Ok(()),
        _ => Err(Error::InvalidOrdering),
    }
}

#[inline]
fn check_store_ordering(order: Ordering) -> Result<(), Error> {
    match order {
        Ordering::Relaxed | Ordering::Release | Ordering::SeqCst => Ok(()),
        _ => Err(Error::InvalidOrdering),
    }
}

#[cfg(test)]
#[path = "mem_test.rs"]
mod tests;
