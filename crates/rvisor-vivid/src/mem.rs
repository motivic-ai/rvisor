//! Guest physical address space composed of non-overlapping [`GuestRam`] regions.

use core::sync::atomic::Ordering;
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
pub struct GuestMemory {
    regions: Vec<Region>,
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
        Ok(Self { regions: sorted })
    }

    /// Returns the number of configured guest RAM regions.
    #[inline]
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    fn find_region(&self, addr: GuestAddress, len: u64) -> Result<(&Region, u64), Error> {
        let end = addr
            .0
            .checked_add(len)
            .ok_or(Error::AddressOverflow { addr: addr.0, len })?;
        let idx = self.regions.partition_point(|r| r.base <= addr.0);
        let region = idx
            .checked_sub(1)
            .and_then(|i| self.regions.get(i))
            .ok_or(Error::OutOfRange { addr: addr.0, len })?;
        if addr.0 >= region.end || end > region.end {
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
}
