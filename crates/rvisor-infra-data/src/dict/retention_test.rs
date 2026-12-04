use std::collections::HashSet;
use std::sync::Arc;

use rvisor_blob::MemoryStore;

use super::super::*;
use crate::catalog::{BlobSpiller, StoredValue};
use crate::proto::{BinReader, BinWriter, Consistency};

fn inline(b: &[u8]) -> StoredValue {
    StoredValue::Inline(Arc::from(b))
}

fn get_val(
    dict: &DictObject,
    key: &[u8],
    eval_now_ms: Option<u64>,
    spiller: &BlobSpiller,
) -> Option<Vec<u8>> {
    let mut out = BinWriter::new();
    dict.get_batch_into_writer(&[key], eval_now_ms, spiller, &mut out)
        .unwrap();
    let mut r = BinReader::new(out.as_slice());
    let count = r.read_u32().unwrap();
    assert_eq!(count, 1);
    let present = r.read_bool_u8("present").unwrap();
    let val = if present {
        let _ver = r.read_u64().unwrap();
        Some(r.read_bytes_vec().unwrap())
    } else {
        None
    };
    r.finish().unwrap();
    val
}

#[test]
fn bounded_capacity_evicts_oldest_deterministically_and_releases_blobs() {
    // Low spill threshold so every value spills to BlobStore.
    let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 4);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 11, 3, 0);

    for i in 1..=5u64 {
        let key = format!("job-{i:03}").into_bytes();
        let val = spiller
            .store_slice(format!("payload-{i:03}").as_bytes())
            .unwrap();
        dict.put_batch(vec![(key, val)], 100 + i);
    }

    assert_eq!(dict.len(), 3);
    assert_eq!(get_val(&dict, b"job-001", Some(200), &spiller), None);
    assert_eq!(get_val(&dict, b"job-002", Some(200), &spiller), None);
    assert_eq!(
        get_val(&dict, b"job-003", Some(200), &spiller).as_deref(),
        Some(b"payload-003".as_slice())
    );
    assert_eq!(
        get_val(&dict, b"job-004", Some(200), &spiller).as_deref(),
        Some(b"payload-004".as_slice())
    );
    assert_eq!(
        get_val(&dict, b"job-005", Some(200), &spiller).as_deref(),
        Some(b"payload-005".as_slice())
    );

    let mut roots = HashSet::new();
    dict.collect_live_blobs(&mut roots);
    assert_eq!(roots.len(), 3, "evicted entries must not retain blob roots");

    // Updating job-003 refreshes its version so job-004 becomes the next eviction victim.
    let val3_new = spiller.store_slice(b"payload-003-v2").unwrap();
    dict.put_batch(vec![(b"job-003".to_vec(), val3_new)], 110);
    let val6 = spiller.store_slice(b"payload-006").unwrap();
    dict.put_batch(vec![(b"job-006".to_vec(), val6)], 111);

    assert_eq!(dict.len(), 3);
    assert_eq!(get_val(&dict, b"job-004", Some(200), &spiller), None);
    assert!(get_val(&dict, b"job-003", Some(200), &spiller).is_some());
    assert!(get_val(&dict, b"job-005", Some(200), &spiller).is_some());
    assert!(get_val(&dict, b"job-006", Some(200), &spiller).is_some());
}

#[test]
fn ttl_filters_reads_non_mutating_and_sweeps_on_write_and_snapshot() {
    let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 64 * 1024);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 0x5555, 16, 500);

    dict.put_batch(vec![(b"k1".to_vec(), inline(b"v1"))], 1_000);
    dict.put_batch(vec![(b"k2".to_vec(), inline(b"v2"))], 1_200);
    assert!(dict.has_expiring_entries());
    assert_eq!(dict.len_at(Some(1_499)), 2);

    // At t = 1_500: k1 expired (1_000 + 500), k2 still live (expires at 1_700).
    assert_eq!(dict.len_at(Some(1_500)), 1);
    assert_eq!(get_val(&dict, b"k1", Some(1_500), &spiller), None);
    assert_eq!(
        get_val(&dict, b"k2", Some(1_500), &spiller).as_deref(),
        Some(b"v2".as_slice())
    );
    // Follower stale read (`eval_now_ms = None`) still sees raw un-swept entries.
    assert_eq!(dict.len_at(None), 2);
    assert_eq!(dict.expired_keys_batch(1_500, 10), vec![b"k1".to_vec()]);

    // Snapshot v5 preserves epoch, expires_at_ms, and rebuilds retention indexes.
    let mut snap = BinWriter::new();
    dict.encode_snapshot(&spiller, &mut snap).unwrap();
    assert_eq!(dict.estimated_snapshot_bytes(), snap.len());

    let restored = DictObject::new_with_retention(Consistency::Regional, 1, 1, 16, 500);
    restored
        .restore_snapshot(&spiller, &mut BinReader::new(snap.as_slice()))
        .unwrap();
    assert_eq!(restored.epoch(), 0x5555);
    assert!(restored.has_expiring_entries());
    assert_eq!(restored.len_at(Some(1_500)), 1);
    assert_eq!(restored.expired_keys_batch(1_500, 10), vec![b"k1".to_vec()]);

    // Writing at t = 1_500 deterministically sweeps k1.
    restored.put_batch(vec![(b"k3".to_vec(), inline(b"v3"))], 1_500);
    assert_eq!(restored.len_at(None), 2); // k2 + k3
    assert_eq!(get_val(&restored, b"k1", None, &spiller), None);
}

#[test]
fn sweep_expired_batch_preserves_concurrently_refreshed_key() {
    let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 64 * 1024);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 0x7777, 16, 500);

    // k1 and k2 both expire at t = 1_500.
    dict.put_batch(
        vec![
            (b"k1".to_vec(), inline(b"v1-old")),
            (b"k2".to_vec(), inline(b"v2-old")),
        ],
        1_000,
    );
    // Simulate a reaper observing expired keys at t = 1_500, followed by a concurrent writer
    // refreshing k1 at t = 1_450 (new expires_at_ms = 1_950) BEFORE the sweep applies!
    assert_eq!(dict.expired_keys_batch(1_500, 10).len(), 2);
    dict.put_batch(vec![(b"k1".to_vec(), inline(b"v1-fresh"))], 1_450);

    // Atomic sweep at t = 1_500 MUST reap only genuinely expired k2 and preserve k1!
    let (swept, _ver) = dict.sweep_expired_batch(1_500, 256);
    assert_eq!(swept, 1);
    assert_eq!(
        get_val(&dict, b"k1", Some(1_500), &spiller).as_deref(),
        Some(b"v1-fresh".as_slice())
    );
    assert_eq!(get_val(&dict, b"k2", None, &spiller), None);
}
