use crate::mem::GuestAddress;

use super::touched_pages_for_regions;

#[test]
fn touched_pages_merges_across_regions_and_skips_out_of_ram() {
    let page = 4096u64;
    let regions = [
        (GuestAddress(0x10_0000), 4 * page), // image [0, 4*page)
        (GuestAddress(0x20_0000), 4 * page), // image [4*page, 8*page)
    ];
    let accesses = [
        // Out of RAM (before first, in hole, after last) and zero-width.
        (0x0, 64),
        (0x10_4000, 64),
        (0x30_0000, 64),
        (0x10_0000, 0),
        // Two adjacent pages in region 0 (unsorted + duplicate).
        (0x10_1010, 16),
        (0x10_0000, 32),
        (0x10_0020, 8),
        // Page 0 of region 1 (image offset 4*page) + page 2 of region 1 (image offset 6*page).
        (0x20_0000, 32),
        (0x20_2ff0, 32), // crosses into page 3 of region 1 -> merges pages 2 and 3
    ];
    assert_eq!(
        touched_pages_for_regions(&regions, &accesses, page),
        vec![(0, 2 * page), (4 * page, page), (6 * page, 2 * page)]
    );
}

#[test]
fn touched_pages_clamps_lower_and_upper_boundary_straddles() {
    let page = 4096u64;
    let regions = [(GuestAddress(0x2000), 2 * page)];

    // Access starts below `base` and straddles into page 0 of the region.
    assert_eq!(
        touched_pages_for_regions(&regions, &[(0x1ff0, 32)], page),
        vec![(0, page)]
    );

    // Access ends right at `base` (no overlap).
    assert_eq!(
        touched_pages_for_regions(&regions, &[(0x1000, 0x1000)], page),
        Vec::new()
    );

    // Access straddles both lower and upper boundaries of the entire region.
    assert_eq!(
        touched_pages_for_regions(&regions, &[(0x1000, 4 * page)], page),
        vec![(0, 2 * page)]
    );

    // Upper boundary straddle into page 1 only.
    assert_eq!(
        touched_pages_for_regions(&regions, &[(0x3ff0, 64)], page),
        vec![(page, page)]
    );
}
