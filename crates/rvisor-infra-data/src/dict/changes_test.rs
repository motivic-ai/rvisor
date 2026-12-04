use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;

use super::*;
use crate::catalog::{BlobSpiller, DEFAULT_BLOB_SPILL_THRESHOLD, StoredValue};
use crate::proto::{BinReader, BinWriter, Consistency, DictChangeEntry, DictChangesResp};

fn test_spiller() -> BlobSpiller {
    BlobSpiller::new(Arc::new(MemoryStore::new()), DEFAULT_BLOB_SPILL_THRESHOLD)
}

fn inline(b: &[u8]) -> StoredValue {
    StoredValue::Inline(Arc::from(b))
}

#[allow(clippy::too_many_arguments)]
fn poll_changes(
    dict: &DictObject,
    after_version: u64,
    after_key: &[u8],
    limit: u32,
    wait_ms: u32,
    now_ms: u64,
    eval_now_ms: Option<u64>,
    spiller: &BlobSpiller,
    shutdown: &AtomicBool,
    cancel: Option<&AtomicBool>,
) -> Result<DictChangesResp, DataError> {
    let mut out = BinWriter::new();
    dict.changes_into_writer(
        after_version,
        after_key,
        limit,
        wait_ms,
        now_ms,
        eval_now_ms,
        spiller,
        shutdown,
        cancel,
        &mut out,
    )?;
    let mut r = BinReader::new(out.as_slice());
    let epoch = r.read_u64().unwrap();
    let current_version = r.read_u64().unwrap();
    let reset_required = r.read_bool_u8("reset_required").unwrap();
    let done = r.read_bool_u8("done").unwrap();
    let count = r.read_checked_count(14).unwrap();
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        entries.push(DictChangeEntry {
            key: r.read_bytes_vec().unwrap(),
            version: r.read_u64().unwrap(),
            deleted: r.read_bool_u8("deleted").unwrap(),
            value: r.read_opt_bytes().unwrap(),
        });
    }
    r.finish().unwrap();
    Ok(DictChangesResp {
        epoch,
        current_version,
        reset_required,
        done,
        entries,
    })
}

#[test]
fn change_log_is_lazy_and_deduplicates_overwrites() {
    let spiller = test_spiller();
    let shutdown = AtomicBool::new(false);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 0xABCD_0001, 0, 0);
    assert!(!dict.has_change_log());

    // First watch on empty dict activates change log at floor_version = 0.
    let resp = poll_changes(
        &dict,
        0,
        b"",
        50,
        0,
        1_000,
        Some(1_000),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(dict.has_change_log());
    assert_eq!(resp.epoch, 0xABCD_0001);
    assert_eq!(resp.current_version, 0);
    assert!(!resp.reset_required);
    assert!(resp.done);
    assert!(resp.entries.is_empty());

    // Overwrite same key 10 times: only 1 slot in the change log at latest version.
    for i in 1..=10u64 {
        dict.put_batch(
            vec![(b"hot".to_vec(), inline(format!("v{i}").as_bytes()))],
            1_000 + i,
        );
    }
    {
        let g = dict.inner.read().unwrap();
        let cl = g.change_log.as_ref().unwrap();
        assert_eq!(cl.len(), 1);
        assert_eq!(cl.floor_version(), 0);
    }

    let resp = poll_changes(
        &dict,
        0,
        b"",
        50,
        0,
        1_020,
        Some(1_020),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(!resp.reset_required);
    assert!(resp.done);
    assert_eq!(resp.current_version, 10);
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].key, b"hot");
    assert_eq!(resp.entries[0].version, 10);
    assert!(!resp.entries[0].deleted);
    assert_eq!(resp.entries[0].value.as_deref(), Some(b"v10".as_slice()));
}

#[test]
fn change_log_pagination_with_after_key_is_exact() {
    let spiller = test_spiller();
    let shutdown = AtomicBool::new(false);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 7, 0, 0);
    let _ = poll_changes(
        &dict,
        0,
        b"",
        10,
        0,
        100,
        Some(100),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();

    // Single batch writes 5 keys at version 1.
    dict.put_batch(
        vec![
            (b"k5".to_vec(), inline(b"5")),
            (b"k2".to_vec(), inline(b"2")),
            (b"k4".to_vec(), inline(b"4")),
            (b"k1".to_vec(), inline(b"1")),
            (b"k3".to_vec(), inline(b"3")),
        ],
        101,
    );
    dict.put_batch(vec![(b"k6".to_vec(), inline(b"6"))], 102);

    let p1 = poll_changes(
        &dict,
        0,
        b"",
        2,
        0,
        103,
        Some(103),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(!p1.reset_required);
    assert!(!p1.done);
    assert_eq!(p1.entries.len(), 2);
    assert_eq!(p1.entries[0].key, b"k1");
    assert_eq!(p1.entries[1].key, b"k2");

    let last = p1.entries.last().unwrap();
    let p2 = poll_changes(
        &dict,
        last.version,
        &last.key,
        2,
        0,
        103,
        Some(103),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(!p2.reset_required);
    assert!(!p2.done);
    assert_eq!(p2.entries.len(), 2);
    assert_eq!(p2.entries[0].key, b"k3");
    assert_eq!(p2.entries[1].key, b"k4");

    let last = p2.entries.last().unwrap();
    let p3 = poll_changes(
        &dict,
        last.version,
        &last.key,
        2,
        0,
        103,
        Some(103),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(!p3.reset_required);
    assert!(p3.done);
    assert_eq!(p3.entries.len(), 2);
    assert_eq!(p3.entries[0].key, b"k5");
    assert_eq!(p3.entries[0].version, 1);
    assert_eq!(p3.entries[1].key, b"k6");
    assert_eq!(p3.entries[1].version, 2);
}

#[test]
fn change_log_wrap_and_clear_trigger_reset_required() {
    let spiller = test_spiller();
    let shutdown = AtomicBool::new(false);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 99, 0, 0);
    dict.set_change_log_capacity_for_test(2);

    dict.put_batch(vec![(b"a".to_vec(), inline(b"1"))], 10);
    dict.put_batch(vec![(b"b".to_vec(), inline(b"2"))], 11);
    dict.put_batch(vec![(b"c".to_vec(), inline(b"3"))], 12);

    // Version 1 was evicted, so after_version = 0 triggers reset_required.
    let r0 = poll_changes(
        &dict,
        0,
        b"",
        10,
        0,
        13,
        Some(13),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(r0.reset_required);
    assert_eq!(r0.current_version, 3);
    assert!(r0.entries.is_empty());

    // after_version = 1 is at floor_version = 1, so it gets versions 2 and 3 cleanly.
    let r1 = poll_changes(
        &dict,
        1,
        b"",
        10,
        0,
        13,
        Some(13),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(!r1.reset_required);
    assert_eq!(r1.entries.len(), 2);
    assert_eq!(r1.entries[0].key, b"b");
    assert_eq!(r1.entries[1].key, b"c");

    // Clear advances floor_version so watchers behind clear get reset_required.
    let (_, clear_ver) = dict.clear(14);
    let rc = poll_changes(
        &dict,
        3,
        b"",
        10,
        0,
        15,
        Some(15),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(rc.reset_required);
    assert_eq!(rc.current_version, clear_ver);
}

#[test]
fn change_log_long_poll_wakes_on_put_and_cancel() {
    let spiller = test_spiller();
    let shutdown = Arc::new(AtomicBool::new(false));
    let dict = Arc::new(DictObject::new_with_retention(
        Consistency::Regional,
        1,
        55,
        0,
        0,
    ));
    let _ = poll_changes(
        &dict,
        0,
        b"",
        10,
        0,
        100,
        Some(100),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();

    // 1. Wake on put.
    let d_writer = Arc::clone(&dict);
    let t0 = Instant::now();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        d_writer.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 101);
    });
    let resp = poll_changes(
        &dict,
        0,
        b"",
        10,
        5_000,
        100,
        Some(100),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    writer.join().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].key, b"k");
    assert_eq!(resp.entries[0].value.as_deref(), Some(b"v".as_slice()));

    // 2. Wake on cancel.
    let cancel = Arc::new(AtomicBool::new(false));
    let c_clone = Arc::clone(&cancel);
    let d_cancel = Arc::clone(&dict);
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        c_clone.store(true, Ordering::SeqCst);
        d_cancel.wake_waiters();
    });
    let err = poll_changes(
        &dict,
        1,
        b"",
        10,
        5_000,
        102,
        Some(102),
        &spiller,
        &shutdown,
        Some(&cancel),
    )
    .unwrap_err();
    canceller.join().unwrap();
    assert!(matches!(err, DataError::Cancelled(_)));
}

#[test]
fn change_log_drops_after_idle_period() {
    let spiller = test_spiller();
    let shutdown = AtomicBool::new(false);
    let dict = DictObject::new_with_retention(Consistency::Regional, 1, 77, 0, 0);
    let _ = poll_changes(
        &dict,
        0,
        b"",
        10,
        0,
        100_000,
        Some(100_000),
        &spiller,
        &shutdown,
        None,
    )
    .unwrap();
    assert!(dict.has_change_log());

    assert!(!dict.drop_change_log_if_idle(159_999, 60_000));
    assert!(dict.has_change_log());
    assert!(dict.drop_change_log_if_idle(160_000, 60_000));
    assert!(!dict.has_change_log());
}
