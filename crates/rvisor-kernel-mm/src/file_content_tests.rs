use super::*;
use rvisor_kernel_frames::ExtentId;

fn ext(file_page: u64, extent_id: u64, start_page: u32, count: u32, cow: bool) -> FileExtent {
    FileExtent::new(
        file_page,
        ExtentSlice::new(ExtentId(extent_id), start_page, count),
        cow,
    )
}

#[test]
fn file_extent_map_coalesce_split_replace_missing_and_truncate() {
    let mut map = FileExtentMap::new();
    map.insert(ext(0, 1, 0, 4, true));
    map.insert(ext(4, 1, 4, 4, true));
    assert_eq!(map.extents().len(), 1);
    assert_eq!(map.cached_pages(), 8);

    // Replace middle 2 pages [3, 5) with writable extent 2 -> splits into 3 entries.
    let displaced = map.replace_range(ext(3, 2, 0, 2, false));
    assert_eq!(displaced, vec![ExtentSlice::new(ExtentId(1), 3, 2)]);
    assert_eq!(map.extents().len(), 3);
    assert_eq!(map.cached_pages(), 8);
    assert_eq!(
        map.find_page_slice(2),
        Some((ExtentSlice::new(ExtentId(1), 2, 1), true))
    );
    assert_eq!(
        map.find_page_slice(3),
        Some((ExtentSlice::new(ExtentId(2), 0, 1), false))
    );
    assert_eq!(
        map.find_page_slice(5),
        Some((ExtentSlice::new(ExtentId(1), 5, 1), true))
    );

    // insert_missing_only over [6, 12): [6, 8) already cached (discarded), [8, 12) inserted!
    let discarded = map.insert_missing_only(ext(6, 3, 0, 6, true));
    assert_eq!(discarded, vec![ExtentSlice::new(ExtentId(3), 0, 2)]);
    assert_eq!(map.cached_pages(), 12);
    assert_eq!(
        map.find_page_slice(8),
        Some((ExtentSlice::new(ExtentId(3), 2, 1), true))
    );

    // Truncate from page 4 -> drops [4, 5) of ext 2, [5, 8) of ext 1, [8, 12) of ext 3.
    let truncated = map.truncate_from(4);
    assert_eq!(
        truncated,
        vec![
            ExtentSlice::new(ExtentId(2), 1, 1),
            ExtentSlice::new(ExtentId(1), 5, 3),
            ExtentSlice::new(ExtentId(3), 2, 4),
        ]
    );
    assert_eq!(map.cached_pages(), 4);
    assert_eq!(map.find(4), None);
    assert_eq!(
        map.find_page_slice(3).unwrap().0,
        ExtentSlice::new(ExtentId(2), 0, 1)
    );
}

#[test]
fn reverse_map_insert_update_remove_and_overlap_queries() {
    let mut rmap = ReverseMap::new();
    let as1 = Handle::from_raw_parts(1, 1);
    let as2 = Handle::from_raw_parts(2, 1);
    let v1 = Handle::from_raw_parts(10, 1);
    let v2 = Handle::from_raw_parts(20, 1);
    let v3 = Handle::from_raw_parts(30, 1);

    let e1 = RmapEntry::new(as1, v1, 0x1000_0000, 4 * PAGE_SIZE_U64, 0, true, Prot::READ);
    let e2 = RmapEntry::new(
        as2,
        v2,
        0x2000_0000,
        6 * PAGE_SIZE_U64,
        2 * PAGE_SIZE_U64,
        true,
        Prot::READ.union(Prot::EXEC),
    );
    let e3 = RmapEntry::new(
        as1,
        v3,
        0x3000_0000,
        2 * PAGE_SIZE_U64,
        10 * PAGE_SIZE_U64,
        false,
        Prot::READ.union(Prot::WRITE),
    );
    rmap.insert(e2);
    rmap.insert(e3);
    rmap.insert(e1);
    assert_eq!(rmap.len(), 3);

    // Page 3 overlaps e1 [0..4) and e2 [2..8), not e3 [10..12).
    let ov = rmap.overlapping(3, 4);
    assert_eq!(ov.len(), 2);
    assert_eq!(
        e1.overlap_guest_range(3, 4),
        Some((0x1000_3000, 0x1000_4000))
    );
    assert_eq!(
        e2.overlap_guest_range(3, 4),
        Some((0x2000_1000, 0x2000_2000))
    );

    // Truncate from page 8 overlaps only e3 [10..12).
    let trunc = rmap.overlapping(8, u64::MAX);
    assert_eq!(trunc, vec![e3]);

    // Exec-overlap queries: e2 [2..8) has EXEC, e1 [0..4) and e3 [10..12) do not.
    assert!(!rmap.has_exec_overlapping(0, 2));
    assert!(rmap.has_exec_overlapping(1, 3));
    assert!(rmap.has_exec_overlapping(3, 4));
    assert!(!rmap.has_exec_overlapping(8, 12));

    // Update e2 (left trim from file page 2 -> 4, len 4 pages).
    let e2_trimmed = RmapEntry::new(
        as2,
        v2,
        0x2000_2000,
        4 * PAGE_SIZE_U64,
        4 * PAGE_SIZE_U64,
        true,
        Prot::READ.union(Prot::EXEC),
    );
    assert!(rmap.update(2, e2_trimmed));
    assert_eq!(rmap.overlapping(3, 4), vec![e1]);
    assert_eq!(rmap.overlapping(4, 5), vec![e2_trimmed]);
    assert!(!rmap.has_exec_overlapping(3, 4));
    assert!(rmap.has_exec_overlapping(4, 5));

    assert!(rmap.remove(0, as1, v1));
    assert!(rmap.remove(4, as2, v2));
    assert!(rmap.remove(10, as1, v3));
    assert!(rmap.is_empty());
}

#[test]
fn shrink_history_detects_truncate_regrow_aba_and_eviction() {
    let mut st = FileContentState::new(8 * PAGE_SIZE_U64, 0);
    assert_eq!(st.min_valid_pages_since(0), 8);

    // Shrink to 2 pages, then regrow to 8 pages: sampled_seq 0 must see min=2!
    let s1 = st.record_shrink(2);
    assert_eq!(s1, 1);
    st.size = 8 * PAGE_SIZE_U64;
    assert_eq!(st.min_valid_pages_since(0), 2);
    assert_eq!(st.min_valid_pages_since(1), 8);

    // Second shrink to 0, then regrow to 6 pages: sampled_seq 0 and 1 both see min=0!
    let s2 = st.record_shrink(0);
    assert_eq!(s2, 2);
    st.size = 6 * PAGE_SIZE_U64;
    assert_eq!(st.min_valid_pages_since(0), 0);
    assert_eq!(st.min_valid_pages_since(1), 0);
    assert_eq!(st.min_valid_pages_since(2), 6);

    // Evict history past MAX_SHRINK_HISTORY (64): sampled_seq 2 must fall back to 0!
    for _ in 0..(MAX_SHRINK_HISTORY + 2) {
        st.record_shrink(5);
    }
    assert_eq!(st.min_valid_pages_since(2), 0);
    // Recent sampled_seq still returns exact minimum (5).
    let latest = st.truncate_shrink_seq;
    assert_eq!(st.min_valid_pages_since(latest - 1), 5);
    assert_eq!(st.min_valid_pages_since(latest), 6);
}
