use std::collections::BTreeSet;
use std::sync::Arc;

use rvisor_blob::MemoryStore;

use super::scan::{build_btree_from_arena, live_key_arena};
use super::*;
use crate::catalog::{BlobSpiller, DEFAULT_BLOB_SPILL_THRESHOLD};
use crate::proto::{BinReader, BinWriter, DictScanResp};

fn test_spiller() -> BlobSpiller {
    BlobSpiller::new(Arc::new(MemoryStore::new()), DEFAULT_BLOB_SPILL_THRESHOLD)
}

fn scan_page(
    dict: &DictObject,
    prefix: &[u8],
    after_key: Option<&[u8]>,
    limit: u32,
    preview_bytes: u32,
    now_ms: u64,
    spiller: &BlobSpiller,
) -> DictScanResp {
    let mut out = BinWriter::new();
    dict.scan_into_writer(
        prefix,
        after_key,
        limit,
        preview_bytes,
        now_ms,
        Some(now_ms),
        spiller,
        &mut out,
    )
    .expect("scan_into_writer");
    let mut r = BinReader::new(out.as_slice());
    let done = r.read_bool_u8("done").unwrap();
    let dict_version = r.read_u64().unwrap();
    let live_len = r.read_u64().unwrap();
    let count = r.read_checked_count(24).unwrap();
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        entries.push(crate::proto::DictScanEntry {
            key: r.read_bytes_vec().unwrap(),
            version: r.read_u64().unwrap(),
            value_len: r.read_u64().unwrap(),
            preview: r.read_bytes_vec().unwrap(),
        });
    }
    r.finish().unwrap();
    DictScanResp {
        done,
        dict_version,
        live_len,
        entries,
    }
}

fn begin_build(dict: &DictObject) -> BTreeSet<Box<[u8]>> {
    let mut g = dict.inner.write().unwrap();
    g.store.begin_scan_index_build();
    let (arena, ends) = live_key_arena(&g.store);
    build_btree_from_arena(&arena, &ends)
}

fn inline(b: &[u8]) -> StoredValue {
    StoredValue::Inline(Arc::from(b))
}

#[test]
fn dict_scan_build_delta_replays_concurrent_writes_deterministically() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(
        vec![
            (b"k1".to_vec(), inline(b"v1")),
            (b"k2".to_vec(), inline(b"v2")),
            (b"k3".to_vec(), inline(b"v3")),
        ],
        100,
    );

    // Simulate Phase 1 + Phase 2 snapshot taken while Building is active.
    let set = begin_build(&dict);

    // Concurrent writes while Phase 3 runs outside the lock:
    // - add k4, delete k2, overwrite k1, add+delete k5, delete+re-put k3.
    dict.put_batch(
        vec![
            (b"k4".to_vec(), inline(b"v4")),
            (b"k1".to_vec(), inline(b"v1-new")),
            (b"k5".to_vec(), inline(b"v5")),
        ],
        101,
    );
    dict.delete_batch(&[b"k2".to_vec(), b"k5".to_vec(), b"k3".to_vec()], 102);
    dict.put_batch(vec![(b"k3".to_vec(), inline(b"v3-resurrected"))], 103);

    // Phase 4: apply delta and install.
    dict.install_scan_index_build(set, 104);

    let resp = scan_page(&dict, b"", None, 10, 64, 104, &spiller);
    assert!(resp.done);
    let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![b"k1".to_vec(), b"k3".to_vec(), b"k4".to_vec()]);
    assert_eq!(dict.scan_index_stats().index_len, 3);
}

#[test]
fn dict_scan_build_delta_handles_concurrent_clear_and_writes() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(
        vec![
            (b"old1".to_vec(), inline(b"v")),
            (b"old2".to_vec(), inline(b"v")),
        ],
        100,
    );

    let set = begin_build(&dict);

    dict.clear(101);
    dict.put_batch(vec![(b"after_clear".to_vec(), inline(b"v"))], 102);

    dict.install_scan_index_build(set, 103);

    let resp = scan_page(&dict, b"", None, 10, 64, 103, &spiller);
    assert!(resp.done);
    let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![b"after_clear".to_vec()]);
}

#[test]
fn dict_scan_index_drops_after_idle_period_when_clock_steps_back() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 1_000_000);
    scan_page(&dict, b"", None, 10, 0, 1_000_000, &spiller);
    assert!(dict.has_scan_index());

    assert!(!dict.drop_index_if_idle(500_000, 60_000));
    assert!(!dict.drop_index_if_idle(559_999, 60_000));
    assert!(dict.drop_index_if_idle(560_000, 60_000));
    assert!(!dict.has_scan_index());
}

#[test]
fn dict_scan_index_idle_period_is_not_shortened_by_an_older_scan_time() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 100);
    scan_page(&dict, b"", None, 10, 0, 50_000, &spiller);
    scan_page(&dict, b"", None, 10, 0, 10_000, &spiller);

    assert!(!dict.drop_index_if_idle(109_999, 60_000));
    assert!(dict.drop_index_if_idle(110_000, 60_000));
}

#[test]
fn dict_scan_index_idle_period_is_not_shortened_by_a_stale_tick() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 100);
    scan_page(&dict, b"", None, 10, 0, 100_000, &spiller);
    scan_page(&dict, b"", None, 10, 0, 159_990, &spiller);

    assert!(!dict.drop_index_if_idle(100_000, 60_000));
    assert!(!dict.drop_index_if_idle(160_000, 60_000));
    assert!(!dict.drop_index_if_idle(219_989, 60_000));
    assert!(dict.drop_index_if_idle(219_990, 60_000));
}

#[test]
fn dict_scan_index_idle_period_is_not_shortened_by_a_tick_one_period_behind() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 100);
    scan_page(&dict, b"", None, 10, 0, 100_000, &spiller);

    // Exactly one idle period behind the last scan: not a clock step, nothing is rewound.
    assert!(!dict.drop_index_if_idle(40_000, 60_000));
    assert!(!dict.drop_index_if_idle(159_999, 60_000));
    assert!(dict.drop_index_if_idle(160_000, 60_000));
}

#[test]
fn dict_scan_restore_snapshot_drops_a_warm_index() {
    let spiller = test_spiller();
    let source = DictObject::new(Consistency::Regional, 1);
    source.put_batch(
        vec![
            (b"new1".to_vec(), inline(b"v")),
            (b"new2".to_vec(), inline(b"v")),
        ],
        100,
    );
    let mut snap = BinWriter::new();
    source.encode_snapshot(&spiller, &mut snap).unwrap();

    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(
        vec![
            (b"old1".to_vec(), inline(b"v")),
            (b"old2".to_vec(), inline(b"v")),
            (b"old3".to_vec(), inline(b"v")),
        ],
        100,
    );
    scan_page(&dict, b"", None, 10, 0, 101, &spiller);
    assert!(dict.has_scan_index());

    dict.restore_snapshot(&spiller, &mut BinReader::new(snap.as_slice()))
        .unwrap();
    assert!(!dict.has_scan_index());
    assert!(!dict.scan_index_stats().has_index);

    let resp = scan_page(&dict, b"", None, 10, 0, 102, &spiller);
    assert!(resp.done);
    let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![b"new1".to_vec(), b"new2".to_vec()]);
    assert_eq!(dict.scan_index_stats().builds, 2);
}

#[test]
fn dict_scan_build_raced_by_snapshot_restore_rebuilds_under_the_write_lock() {
    let spiller = test_spiller();
    let source = DictObject::new(Consistency::Regional, 1);
    source.put_batch(vec![(b"new1".to_vec(), inline(b"v"))], 100);
    let mut snap = BinWriter::new();
    source.encode_snapshot(&spiller, &mut snap).unwrap();

    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(
        vec![
            (b"old1".to_vec(), inline(b"v")),
            (b"old2".to_vec(), inline(b"v")),
        ],
        100,
    );
    let stale = begin_build(&dict);
    dict.restore_snapshot(&spiller, &mut BinReader::new(snap.as_slice()))
        .unwrap();
    dict.install_scan_index_build(stale, 101);
    assert!(dict.has_scan_index());
    let stats = dict.scan_index_stats();
    assert!(stats.has_index);
    assert_eq!(stats.index_len, 1);
    assert_eq!(stats.builds, 1);

    let resp = scan_page(&dict, b"", None, 10, 0, 101, &spiller);
    assert!(resp.done);
    let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![b"new1".to_vec()]);
    assert_eq!(dict.scan_index_stats().builds, 1);
}

#[test]
fn dict_scan_build_delta_overflow_rebuilds_under_the_write_lock() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"zzzz".to_vec(), inline(b"v"))], 100);
    let stale = begin_build(&dict);
    let burst: Vec<(Vec<u8>, StoredValue)> = (0..=MAX_SCAN_BUILD_OPS as u32)
        .map(|i| (i.to_be_bytes().to_vec(), inline(b"v")))
        .collect();
    dict.put_batch(burst, 101);
    dict.install_scan_index_build(stale, 102);

    let stats = dict.scan_index_stats();
    assert!(stats.has_index);
    assert_eq!(stats.index_len, MAX_SCAN_BUILD_OPS + 2);
    let resp = scan_page(&dict, b"", None, 2, 0, 102, &spiller);
    assert!(!resp.done);
    let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![vec![0, 0, 0, 0], vec![0, 0, 0, 1]]);
}
