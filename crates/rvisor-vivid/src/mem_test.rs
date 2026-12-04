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
