//! Guest physical address space composed of non-overlapping [`GuestRam`] regions.

use core::sync::atomic::Ordering;
use std::io::{Read, Write};
use std::sync::Arc;

use rvisor_kernel_platform::GuestRam;

use crate::error::Error;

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
mod tests {
    use super::*;
    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, LinuxHost};

    const REGION_SIZE: usize = 64 * 1024;

    fn alloc_ram(bytes: usize) -> Arc<GuestRam> {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(bytes).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        Arc::new(ram)
    }

    #[test]
    fn device_region_is_reachable_and_left_out_of_the_ram_image() {
        const DEVICE_BASE: u64 = 0x1_0000_0000;
        let len = REGION_SIZE as u64;
        let mut mem = GuestMemory::new([(GuestAddress(0), alloc_ram(REGION_SIZE))]).expect("ram");

        for (base, bytes) in [(len - 1, REGION_SIZE), (0, 2 * REGION_SIZE)] {
            assert_eq!(
                mem.add_device_region(GuestAddress(base), alloc_ram(bytes)),
                Err(Error::OverlappingRegions)
            );
        }
        assert_eq!(
            mem.add_device_region(GuestAddress(u64::MAX - 1), alloc_ram(REGION_SIZE)),
            Err(Error::RegionOverflow)
        );
        mem.add_device_region(GuestAddress(DEVICE_BASE), alloc_ram(REGION_SIZE))
            .expect("device region");
        assert_eq!(
            mem.add_device_region(GuestAddress(DEVICE_BASE + len - 1), alloc_ram(REGION_SIZE)),
            Err(Error::OverlappingRegions)
        );
        mem.add_device_region(GuestAddress(DEVICE_BASE + len), alloc_ram(REGION_SIZE))
            .expect("adjacent device region");
        assert_eq!(mem.region_count(), 1);

        mem.write(GuestAddress(8), b"ram").expect("write ram");
        mem.write(GuestAddress(DEVICE_BASE + 8), b"device")
            .expect("write device");
        mem.store_u32(GuestAddress(DEVICE_BASE + len), 7, Ordering::Release)
            .expect("store");
        let mut got = [0u8; 6];
        mem.read(GuestAddress(DEVICE_BASE + 8), &mut got)
            .expect("read device");
        assert_eq!(&got, b"device");
        assert_eq!(
            mem.load_u32(GuestAddress(DEVICE_BASE + len), Ordering::Acquire),
            Ok(7)
        );
        assert_eq!(
            mem.check_range(GuestAddress(DEVICE_BASE + len - 2), 4),
            Err(Error::OutOfRange {
                addr: DEVICE_BASE + len - 2,
                len: 4,
            })
        );
        assert_eq!(
            mem.check_range(GuestAddress(len), 1),
            Err(Error::OutOfRange { addr: len, len: 1 })
        );

        let mut image = Vec::new();
        mem.copy_all_to(&mut image).expect("copy");
        assert_eq!(image.len(), REGION_SIZE);
        assert_eq!(&image[8..11], b"ram");

        let mut input = vec![0x5au8; REGION_SIZE];
        input.push(0xff);
        let mut reader = input.as_slice();
        mem.fill_all_from(&mut reader, false).expect("fill");
        assert_eq!(reader.len(), 1);
        mem.read(GuestAddress(DEVICE_BASE + 8), &mut got)
            .expect("read device");
        assert_eq!(&got, b"device");

        let page = rvisor_kernel_platform::dirty_page_bytes();
        assert_eq!(
            mem.populate_image_range(len, page, page),
            Err(Error::RamPieceOutOfBounds {
                image_offset: len,
                len: page,
                ram_bytes: len,
            })
        );
    }

    #[test]
    fn populate_image_range_checks_alignment_and_bounds_and_spans_regions() {
        let page = rvisor_kernel_platform::dirty_page_bytes();
        let region_bytes = REGION_SIZE.max((2 * page) as usize);
        let len = region_bytes as u64;
        let mem = GuestMemory::new([
            (GuestAddress(0), alloc_ram(region_bytes)),
            (GuestAddress(0x1_0000_0000), alloc_ram(region_bytes)),
        ])
        .expect("two regions");

        assert_eq!(mem.populate_image_range(0, 2 * len, page), Ok(()));
        assert_eq!(mem.populate_image_range(len - page, 2 * page, page), Ok(()));
        assert_eq!(mem.populate_image_range(2 * len, 0, page), Ok(()));
        assert_eq!(
            mem.populate_image_range(1, page, page),
            Err(Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: page,
            })
        );
        assert_eq!(
            mem.populate_image_range(0, page + 1, page),
            Err(Error::RamPieceNotAligned {
                field: "len",
                value: page + 1,
                align: page,
            })
        );
        assert_eq!(
            mem.populate_image_range(2 * len - page, 2 * page, page),
            Err(Error::RamPieceOutOfBounds {
                image_offset: 2 * len - page,
                len: 2 * page,
                ram_bytes: 2 * len,
            })
        );
    }

    #[test]
    fn guest_address_helpers() {
        let a = GuestAddress(0x1000);
        assert_eq!(a.raw(), 0x1000);
        assert_eq!(a.checked_add(0x20), Some(GuestAddress(0x1020)));
        assert_eq!(GuestAddress(u64::MAX).checked_add(1), None);
        assert!(a.is_aligned(16));
        assert!(!GuestAddress(0x1001).is_aligned(2));
        assert!(!a.is_aligned(0));
    }

    #[test]
    fn rejects_overlapping_and_overflowing_regions() {
        let r0 = alloc_ram(REGION_SIZE);
        let r1 = alloc_ram(REGION_SIZE);
        let len = r0.len();

        assert_eq!(
            GuestMemory::new([(GuestAddress(u64::MAX - len + 1), Arc::clone(&r0))]).err(),
            Some(Error::RegionOverflow)
        );
        assert_eq!(
            GuestMemory::new([
                (GuestAddress(0x10000), Arc::clone(&r0)),
                (GuestAddress(0x10000 + len - 4096), Arc::clone(&r1)),
            ])
            .err(),
            Some(Error::OverlappingRegions)
        );
        assert_eq!(
            GuestMemory::new([
                (GuestAddress(0x10000), Arc::clone(&r0)),
                (GuestAddress(0x10000), Arc::clone(&r1)),
            ])
            .err(),
            Some(Error::OverlappingRegions)
        );
    }

    #[test]
    fn sorts_regions_and_rejects_cross_region_or_hole_access() {
        let r_low = alloc_ram(REGION_SIZE);
        let r_adj = alloc_ram(REGION_SIZE);
        let r_high = alloc_ram(REGION_SIZE);
        let len = r_low.len();

        let mem = GuestMemory::new([
            (GuestAddress(0x10_0000), r_high),
            (GuestAddress(0x10000), r_low),
            (GuestAddress(0x10000 + len), r_adj),
        ])
        .expect("GuestMemory::new");
        assert_eq!(mem.region_count(), 3);

        mem.write(GuestAddress(0x10000), b"hello")
            .expect("write low");
        let mut buf = [0u8; 5];
        mem.read(GuestAddress(0x10000), &mut buf).expect("read low");
        assert_eq!(&buf, b"hello");

        mem.write(GuestAddress(0x10_0000 + len - 4), &[1, 2, 3, 4])
            .expect("write high end");
        let mut tail = [0u8; 4];
        mem.read(GuestAddress(0x10_0000 + len - 4), &mut tail)
            .expect("read high end");
        assert_eq!(tail, [1, 2, 3, 4]);

        // Spanning adjacent regions must be rejected.
        let boundary = 0x10000 + len;
        assert_eq!(
            mem.check_range(GuestAddress(boundary - 2), 4),
            Err(Error::OutOfRange {
                addr: boundary - 2,
                len: 4,
            })
        );
        // Hole before first region and between regions.
        assert_eq!(
            mem.check_range(GuestAddress(0x0), 1),
            Err(Error::OutOfRange { addr: 0, len: 1 })
        );
        assert_eq!(
            mem.check_range(GuestAddress(boundary + len), 0),
            Err(Error::OutOfRange {
                addr: boundary + len,
                len: 0,
            })
        );
        // Overflowing range.
        assert_eq!(
            mem.check_range(GuestAddress(u64::MAX - 3), 8),
            Err(Error::AddressOverflow {
                addr: u64::MAX - 3,
                len: 8,
            })
        );
    }

    #[test]
    fn atomic_loads_and_stores_check_alignment_and_ordering() {
        let mem = GuestMemory::new([(GuestAddress(0x20000), alloc_ram(REGION_SIZE))])
            .expect("GuestMemory::new");

        mem.store_u16(GuestAddress(0x20000), 0xbeef, Ordering::Release)
            .expect("store_u16");
        assert_eq!(
            mem.load_u16(GuestAddress(0x20000), Ordering::Acquire),
            Ok(0xbeef)
        );
        mem.store_u32(GuestAddress(0x20004), 0x1234_5678, Ordering::Release)
            .expect("store_u32");
        assert_eq!(
            mem.load_u32(GuestAddress(0x20004), Ordering::Acquire),
            Ok(0x1234_5678)
        );
        mem.store_u64(
            GuestAddress(0x20008),
            0x0102_0304_0506_0708,
            Ordering::SeqCst,
        )
        .expect("store_u64");
        assert_eq!(
            mem.load_u64(GuestAddress(0x20008), Ordering::SeqCst),
            Ok(0x0102_0304_0506_0708)
        );

        assert_eq!(
            mem.load_u16(GuestAddress(0x20001), Ordering::Relaxed),
            Err(Error::UnalignedAccess {
                addr: 0x20001,
                align: 2,
            })
        );
        assert_eq!(
            mem.load_u32(GuestAddress(0x20002), Ordering::Relaxed),
            Err(Error::UnalignedAccess {
                addr: 0x20002,
                align: 4,
            })
        );
        assert_eq!(
            mem.load_u64(GuestAddress(0x20004), Ordering::Relaxed),
            Err(Error::UnalignedAccess {
                addr: 0x20004,
                align: 8,
            })
        );
        assert_eq!(
            mem.load_u16(GuestAddress(0x20000), Ordering::Release),
            Err(Error::InvalidOrdering)
        );
        assert_eq!(
            mem.store_u16(GuestAddress(0x20000), 1, Ordering::Acquire),
            Err(Error::InvalidOrdering)
        );
    }

    #[test]
    fn copy_and_fill_round_trip_multi_region_and_reject_short_stream() {
        use std::io::{Cursor, ErrorKind};

        let src = GuestMemory::new([
            (GuestAddress(0x1_0000_0000), alloc_ram(REGION_SIZE)),
            (GuestAddress(0x0), alloc_ram(REGION_SIZE)),
        ])
        .expect("src mem");

        src.write(GuestAddress(0x123), b"low-region-bytes")
            .expect("write low");
        src.write(GuestAddress(0x1_0000_0000 + 0x5000), b"high-region-bytes")
            .expect("write high");

        let mut blob = Vec::new();
        src.copy_all_to(&mut blob).expect("copy_all_to");
        assert_eq!(blob.len(), 2 * REGION_SIZE);
        assert_eq!(&blob[0x123..0x123 + 16], b"low-region-bytes");
        assert_eq!(
            &blob[REGION_SIZE + 0x5000..REGION_SIZE + 0x5000 + 17],
            b"high-region-bytes"
        );

        let dst = GuestMemory::new([
            (GuestAddress(0x0), alloc_ram(REGION_SIZE)),
            (GuestAddress(0x1_0000_0000), alloc_ram(REGION_SIZE)),
        ])
        .expect("dst mem");
        dst.fill_all_from(&mut Cursor::new(&blob), true)
            .expect("fill_all_from");

        let mut back = Vec::new();
        dst.copy_all_to(&mut back).expect("copy_all_to dst");
        assert_eq!(back, blob);

        let dst_short = GuestMemory::new([
            (GuestAddress(0x0), alloc_ram(REGION_SIZE)),
            (GuestAddress(0x1_0000_0000), alloc_ram(REGION_SIZE)),
        ])
        .expect("dst_short");
        assert_eq!(
            dst_short.fill_all_from(&mut Cursor::new(&blob[..blob.len() - 1]), true),
            Err(Error::Io(ErrorKind::UnexpectedEof))
        );
    }
}
