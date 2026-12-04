use super::*;

#[test]
fn extent_ring_lazy_cow_and_scatter_gather() {
    let mut pool = ExtentFreeList::default();
    let mut ring = ExtentRingBuf::new(256 * 1024);
    assert_eq!(ring.resident_bytes(), 0);

    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(ring.write(&data, &mut pool), data.len());
    assert_eq!(ring.resident_extents(), 3);

    // CoW snapshot shares extents with 0 copies.
    let snap = ring.snapshot_cow();
    assert_eq!(snap.len, data.len());
    assert_eq!(snap.extents.len(), 3);
    assert!(ring.extents[0].is_shared());

    // Scatter-gather peek matches exactly across extent boundaries.
    let mut peeked = vec![0u8; 5000];
    assert_eq!(ring.peek_at_into(3000, &mut peeked), 5000);
    assert_eq!(&peeked[..], &data[3000..8000]);

    let mut gathered = Vec::new();
    let visited = ring.for_each_slice(1234, 6000, |s| gathered.extend_from_slice(s));
    assert_eq!(visited, 6000);
    assert_eq!(&gathered[..], &data[1234..7234]);

    // Writing into the last shared extent triggers CoW only on that extent.
    let more = vec![0xAAu8; 128];
    assert_eq!(ring.write(&more, &mut pool), 128);
    assert_eq!(ring.cow_copies(), 1);
    assert_eq!(snap.to_bytes(), data);

    // Consuming releases all extents cleanly.
    assert_eq!(ring.consume(ring.len(), &mut pool), data.len() + 128);
    assert_eq!(ring.resident_extents(), 0);
    assert!(ring.is_empty());
}

#[test]
fn column_store_dirty_page_tracking_and_restore() {
    let mut col = ColumnStore::<64>::with_capacity(200);
    col.ensure_row(199);
    col.clear_dirty_bits();
    assert_eq!(col.dirty_page_count(), 0);

    // Row 0 is page 0; row 130 is page 2 (64 rows/page).
    col.row_bytes_mut(0)[0..4].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    col.row_bytes_mut(130)[0..4].copy_from_slice(&0x5566_7788u32.to_le_bytes());
    assert_eq!(col.dirty_page_count(), 2);

    let mut delta = DirtyColumnPages::default();
    assert_eq!(col.snapshot_dirty_pages(&mut delta), 2);
    assert_eq!(delta.page_indices, vec![0, 2]);
    assert_eq!(col.dirty_page_count(), 0);

    let full = col.snapshot_all_pages();
    let restored = ColumnStore::<64>::restore_from_pages(&full).unwrap();
    assert_eq!(&restored.row_bytes(0)[0..4], &0x1122_3344u32.to_le_bytes());
    assert_eq!(
        &restored.row_bytes(130)[0..4],
        &0x5566_7788u32.to_le_bytes()
    );
}
