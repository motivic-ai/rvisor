use super::*;

#[test]
fn merge_platform_frames_and_host_bitmap_deduplicates_and_clamps() {
    let mut set = DirtyPageSet::new();
    let r1 = RegionId(10);
    let r2 = RegionId(20);
    set.insert(DirtyPage::new(r1, 2));

    // Platform dirty ranges: (r1, 2..3) [duplicate], (r2, 5..7) [two pages], empty range [ignored].
    let platform = DirtyFrames {
        ranges: vec![
            DirtyRange {
                region: r1,
                page_offset: 2,
                page_count: 1,
            },
            DirtyRange {
                region: r2,
                page_offset: 5,
                page_count: 2,
            },
            DirtyRange {
                region: r2,
                page_offset: 99,
                page_count: 0,
            },
        ],
    };
    set.merge_platform_frames(&platform);

    // Host bitmap for 70 pages starting at page_offset 100:
    // word 0 has bits 0 and 63 set -> pages 100 and 163.
    // word 1 has bits 5 and 20 set -> page 169 is in range (< 70), bit 20 (rel=84 >= 70) must be ignored!
    let bitmap = [(1u64 << 0) | (1u64 << 63), (1u64 << 5) | (1u64 << 20)];
    set.merge_host_bitmap(r1, 100, 70, &bitmap);

    let pages = set.into_vec();
    assert_eq!(
        pages,
        vec![
            DirtyPage::new(r1, 2),
            DirtyPage::new(r1, 100),
            DirtyPage::new(r1, 163),
            DirtyPage::new(r1, 169),
            DirtyPage::new(r2, 5),
            DirtyPage::new(r2, 6),
        ]
    );
}

#[test]
fn to_dirty_frames_coalesces_contiguous_ranges_per_region() {
    let mut set = DirtyPageSet::new();
    set.insert_range(RegionId(1), 4, 3); // 4, 5, 6
    set.insert(DirtyPage::new(RegionId(1), 10));
    set.insert_range(RegionId(2), 0, 2); // 0, 1
    let projected = set.to_dirty_frames();
    assert_eq!(
        projected.ranges,
        vec![
            DirtyRange {
                region: RegionId(1),
                page_offset: 4,
                page_count: 3,
            },
            DirtyRange {
                region: RegionId(1),
                page_offset: 10,
                page_count: 1,
            },
            DirtyRange {
                region: RegionId(2),
                page_offset: 0,
                page_count: 2,
            },
        ]
    );

    let mut roundtrip = DirtyPageSet::new();
    roundtrip.merge_platform_frames(&projected);
    assert_eq!(roundtrip, set);
}
