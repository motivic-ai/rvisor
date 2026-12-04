use super::*;

#[test]
fn layout_for_20k_workers_and_1024_requests_fits_inside_4_mib() {
    let layout = BatchMemoryLayout::compute(20_000, 1_024, 2_048, 2_048, MAX_PLUGIN_MEMORY_BYTES)
        .expect("20k workers + 1024 requests must fit in 4 MiB");
    assert_eq!(layout.workers_len, 1_280_000);
    assert!(layout.end_off < 2 * 1024 * 1024);
    assert_eq!(layout.workers_off % 64, 0);
    assert_eq!((layout.workers_off + layout.col_offsets.worker_id) % 8, 0);
}
