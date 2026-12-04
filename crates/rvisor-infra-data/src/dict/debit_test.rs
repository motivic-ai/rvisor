use std::sync::Arc;

use rvisor_blob::MemoryStore;

use super::*;
use crate::catalog::{BlobSpiller, DEFAULT_BLOB_SPILL_THRESHOLD, StoredValue};
use crate::proto::{
    BinReader, BinWriter, Consistency, DICT_DEBIT_FLAG_CREATE_IF_MISSING,
    DICT_DEBIT_FLAG_SATURATING, DictDebitItem, DictDebitStatus, QuotaAccountValue,
};

fn test_spiller() -> BlobSpiller {
    BlobSpiller::new(Arc::new(MemoryStore::new()), DEFAULT_BLOB_SPILL_THRESHOLD)
}

fn item(key: &[u8], amount: i64, floor: i64, debit_id: u128, flags: u8) -> DictDebitItem {
    DictDebitItem {
        account_key: key.to_vec(),
        amount,
        floor,
        debit_id,
        flags,
    }
}

fn read_account(dict: &DictObject, key: &[u8], spiller: &BlobSpiller) -> Option<QuotaAccountValue> {
    let mut out = BinWriter::new();
    dict.get_batch_into_writer(&[key], None, spiller, &mut out)
        .expect("get_batch_into_writer");
    let mut r = BinReader::new(out.as_slice());
    assert_eq!(r.read_u32().unwrap(), 1);
    let present = r.read_bool_u8("present").unwrap();
    if !present {
        r.finish().unwrap();
        return None;
    }
    let _ver = r.read_u64().unwrap();
    let bytes = r.read_bytes_slice().unwrap();
    let acct = QuotaAccountValue::decode(bytes).expect("decode QuotaAccountValue");
    r.finish().unwrap();
    Some(acct)
}

#[test]
fn quota_account_value_roundtrip_and_length_validation() {
    let v = QuotaAccountValue::new(-123_456_789, 987_654_321);
    let enc = v.encode();
    assert_eq!(enc.len(), 16);
    assert_eq!(QuotaAccountValue::decode(&enc).unwrap(), v);

    for bad_len in [0usize, 1, 8, 15, 17, 32] {
        let buf = vec![0u8; bad_len];
        let err = QuotaAccountValue::decode(&buf).unwrap_err();
        assert!(matches!(err, DataError::InvalidArgument(_)));
    }
}

#[test]
fn saturating_debit_crosses_floor_once_and_credit_revives() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);

    // Create + top up tenant A with 100 units (credit = -100).
    let r1 = dict
        .debit_batch(
            &[item(
                b"tenant-a",
                -100,
                0,
                1,
                DICT_DEBIT_FLAG_CREATE_IF_MISSING,
            )],
            1000,
            &spiller,
        )
        .unwrap();
    assert_eq!(r1.version, 1);
    assert_eq!(r1.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!r1.outcomes[0].crossed_floor);
    assert!(!r1.outcomes[0].exhausted);
    assert_eq!(r1.outcomes[0].prev_balance, 0);
    assert_eq!(r1.outcomes[0].new_balance, 100);
    assert_eq!(r1.outcomes[0].actual_debited, 0);
    assert_eq!(r1.outcomes[0].total_debited, 0);

    // Debit 60 -> balance 40, not exhausted.
    let r2 = dict
        .debit_batch(
            &[item(b"tenant-a", 60, 0, 2, DICT_DEBIT_FLAG_SATURATING)],
            1001,
            &spiller,
        )
        .unwrap();
    assert_eq!(r2.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!r2.outcomes[0].crossed_floor);
    assert!(!r2.outcomes[0].exhausted);
    assert_eq!(r2.outcomes[0].prev_balance, 100);
    assert_eq!(r2.outcomes[0].new_balance, 40);
    assert_eq!(r2.outcomes[0].actual_debited, 60);
    assert_eq!(r2.outcomes[0].total_debited, 60);

    // Saturating debit 75 -> clamps to 0, actual_debited = 40, crossed_floor = true, exhausted = true.
    let r3 = dict
        .debit_batch(
            &[item(b"tenant-a", 75, 0, 3, DICT_DEBIT_FLAG_SATURATING)],
            1002,
            &spiller,
        )
        .unwrap();
    assert_eq!(r3.outcomes[0].status, DictDebitStatus::Applied);
    assert!(r3.outcomes[0].crossed_floor);
    assert!(r3.outcomes[0].exhausted);
    assert_eq!(r3.outcomes[0].prev_balance, 40);
    assert_eq!(r3.outcomes[0].new_balance, 0);
    assert_eq!(r3.outcomes[0].actual_debited, 40);
    assert_eq!(r3.outcomes[0].total_debited, 100);

    // Second saturating debit while already at 0 -> stays 0, crossed_floor = false, actual_debited = 0.
    let r4 = dict
        .debit_batch(
            &[item(b"tenant-a", 25, 0, 4, DICT_DEBIT_FLAG_SATURATING)],
            1003,
            &spiller,
        )
        .unwrap();
    assert_eq!(r4.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!r4.outcomes[0].crossed_floor);
    assert!(r4.outcomes[0].exhausted);
    assert_eq!(r4.outcomes[0].prev_balance, 0);
    assert_eq!(r4.outcomes[0].new_balance, 0);
    assert_eq!(r4.outcomes[0].actual_debited, 0);
    assert_eq!(r4.outcomes[0].total_debited, 100);

    // Credit 50 revives tenant A -> exhausted = false.
    let r5 = dict
        .debit_batch(&[item(b"tenant-a", -50, 0, 5, 0)], 1004, &spiller)
        .unwrap();
    assert_eq!(r5.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!r5.outcomes[0].crossed_floor);
    assert!(!r5.outcomes[0].exhausted);
    assert_eq!(r5.outcomes[0].prev_balance, 0);
    assert_eq!(r5.outcomes[0].new_balance, 50);
    assert_eq!(r5.outcomes[0].total_debited, 100);

    // Exact hit to floor (50 - 50 = 0) also fires crossed_floor = true once.
    let r6 = dict
        .debit_batch(&[item(b"tenant-a", 50, 0, 6, 0)], 1005, &spiller)
        .unwrap();
    assert_eq!(r6.outcomes[0].status, DictDebitStatus::Applied);
    assert!(r6.outcomes[0].crossed_floor);
    assert!(r6.outcomes[0].exhausted);
    assert_eq!(r6.outcomes[0].new_balance, 0);
    assert_eq!(r6.outcomes[0].actual_debited, 50);
    assert_eq!(r6.outcomes[0].total_debited, 150);

    assert_eq!(
        read_account(&dict, b"tenant-a", &spiller),
        Some(QuotaAccountValue::new(0, 150))
    );
}

#[test]
fn strict_debit_rejection_and_missing_account_not_cached_in_dedup() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);

    // Missing account without CREATE_IF_MISSING -> Missing, not mutated, not cached in dedup.
    let r_miss = dict
        .debit_batch(&[item(b"tenant-b", 10, 0, 100, 0)], 1000, &spiller)
        .unwrap();
    assert_eq!(r_miss.version, 0);
    assert_eq!(r_miss.outcomes[0].status, DictDebitStatus::Missing);
    assert!(!r_miss.outcomes[0].exhausted);
    assert_eq!(dict.debit_dedup_len_for_test(), 0);
    assert!(read_account(&dict, b"tenant-b", &spiller).is_none());

    // Create account with balance 5.
    dict.debit_batch(
        &[item(
            b"tenant-b",
            -5,
            0,
            101,
            DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        )],
        1001,
        &spiller,
    )
    .unwrap();
    let ver_after_create = dict.version();

    // Strict debit of 10 with same debit_id=100 -> Insufficient (not stale Missing!), not mutated, not cached.
    let r_insuff = dict
        .debit_batch(&[item(b"tenant-b", 10, 0, 100, 0)], 1002, &spiller)
        .unwrap();
    assert_eq!(r_insuff.version, ver_after_create);
    assert_eq!(r_insuff.outcomes[0].status, DictDebitStatus::Insufficient);
    assert!(!r_insuff.outcomes[0].deduplicated);
    assert!(!r_insuff.outcomes[0].exhausted);
    assert_eq!(r_insuff.outcomes[0].prev_balance, 5);
    assert_eq!(r_insuff.outcomes[0].new_balance, 5);
    assert_eq!(r_insuff.outcomes[0].actual_debited, 0);

    // Top up +10 -> balance 15, then retry exact same debit_id=100 -> now succeeds!
    dict.debit_batch(&[item(b"tenant-b", -10, 0, 102, 0)], 1003, &spiller)
        .unwrap();
    let r_ok = dict
        .debit_batch(&[item(b"tenant-b", 10, 0, 100, 0)], 1004, &spiller)
        .unwrap();
    assert_eq!(r_ok.outcomes[0].status, DictDebitStatus::Applied);
    assert!(!r_ok.outcomes[0].deduplicated);
    assert_eq!(r_ok.outcomes[0].prev_balance, 15);
    assert_eq!(r_ok.outcomes[0].new_balance, 5);
    assert_eq!(r_ok.outcomes[0].actual_debited, 10);
    assert_eq!(r_ok.outcomes[0].total_debited, 10);
}

#[test]
fn idempotency_within_same_batch_and_across_fifo_eviction() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.set_debit_dedup_capacity_for_test(3);

    // Seed balance 1000.
    dict.debit_batch(
        &[item(
            b"t1",
            -1000,
            0,
            0, // non-idempotent seed
            DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        )],
        1000,
        &spiller,
    )
    .unwrap();

    // Same-batch duplicate debit_id=10 charges only once!
    let r = dict
        .debit_batch(
            &[
                item(b"t1", 25, 0, 10, 0),
                item(b"t1", 25, 0, 10, 0),
                item(b"t1", 30, 0, 11, 0),
            ],
            1001,
            &spiller,
        )
        .unwrap();
    assert_eq!(r.outcomes.len(), 3);
    assert!(!r.outcomes[0].deduplicated);
    assert_eq!(r.outcomes[0].new_balance, 975);
    assert!(r.outcomes[1].deduplicated);
    assert_eq!(r.outcomes[1].new_balance, 975);
    assert!(!r.outcomes[2].deduplicated);
    assert_eq!(r.outcomes[2].prev_balance, 975);
    assert_eq!(r.outcomes[2].new_balance, 945);
    assert_eq!(dict.debit_dedup_len_for_test(), 2);

    // Insert debit_id=12 (fills capacity=3) and debit_id=13 (evicts FIFO oldest: debit_id=10).
    dict.debit_batch(
        &[item(b"t1", 10, 0, 12, 0), item(b"t1", 10, 0, 13, 0)],
        1002,
        &spiller,
    )
    .unwrap();
    assert_eq!(dict.debit_dedup_len_for_test(), 3);

    // debit_id=11 is still cached -> deduplicated.
    let r_still = dict
        .debit_batch(&[item(b"t1", 30, 0, 11, 0)], 1003, &spiller)
        .unwrap();
    assert!(r_still.outcomes[0].deduplicated);
    assert_eq!(r_still.outcomes[0].new_balance, 945);

    // debit_id=10 was evicted -> executes freshly.
    let r_evicted = dict
        .debit_batch(&[item(b"t1", 25, 0, 10, 0)], 1004, &spiller)
        .unwrap();
    assert!(!r_evicted.outcomes[0].deduplicated);
    assert_eq!(r_evicted.outcomes[0].prev_balance, 925);
    assert_eq!(r_evicted.outcomes[0].new_balance, 900);
}

#[test]
fn overflow_checks_for_balance_and_total_debited() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);

    // Seed account near i64::MAX balance and u64::MAX total_debited.
    let near_max = QuotaAccountValue::new(i64::MAX - 5, u64::MAX - 3).encode();
    dict.put_batch(
        vec![(b"ovf".to_vec(), StoredValue::from_slice(&near_max))],
        1000,
    );

    // Credit +10 overflows i64::MAX -> Overflow, unchanged.
    let r_cred = dict
        .debit_batch(&[item(b"ovf", -10, 0, 1, 0)], 1001, &spiller)
        .unwrap();
    assert_eq!(r_cred.outcomes[0].status, DictDebitStatus::Overflow);
    assert_eq!(r_cred.outcomes[0].new_balance, i64::MAX - 5);

    // Debit 10 overflows u64::MAX total_debited -> Overflow, unchanged.
    let r_deb = dict
        .debit_batch(&[item(b"ovf", 10, 0, 2, 0)], 1002, &spiller)
        .unwrap();
    assert_eq!(r_deb.outcomes[0].status, DictDebitStatus::Overflow);
    assert_eq!(r_deb.outcomes[0].total_debited, u64::MAX - 3);

    // Debit 3 fits in u64::MAX -> succeeds.
    let r_ok = dict
        .debit_batch(&[item(b"ovf", 3, 0, 3, 0)], 1003, &spiller)
        .unwrap();
    assert_eq!(r_ok.outcomes[0].status, DictDebitStatus::Applied);
    assert_eq!(r_ok.outcomes[0].total_debited, u64::MAX);
}

#[test]
fn non_16_byte_value_rejects_whole_batch_atomically() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);

    let valid = QuotaAccountValue::new(100, 0).encode();
    dict.put_batch(
        vec![
            (b"good".to_vec(), StoredValue::from_slice(&valid)),
            (b"bad".to_vec(), StoredValue::from_slice(b"not-16-bytes")),
        ],
        1000,
    );
    let ver_before = dict.version();

    // Batch touches `good` first, then `bad` -> MUST fail atomically without mutating `good`!
    let err = dict
        .debit_batch(
            &[item(b"good", 40, 0, 50, 0), item(b"bad", 10, 0, 51, 0)],
            1001,
            &spiller,
        )
        .unwrap_err();
    assert!(matches!(err, DataError::InvalidArgument(_)));
    assert_eq!(dict.version(), ver_before);
    assert_eq!(
        read_account(&dict, b"good", &spiller),
        Some(QuotaAccountValue::new(100, 0))
    );
    assert_eq!(dict.debit_dedup_len_for_test(), 0);
}

#[test]
fn dict_scan_interop_and_snapshot_roundtrip_exact_size() {
    let spiller = test_spiller();
    let dict = DictObject::new(Consistency::Regional, 1);

    // Empty dict snapshot size matches estimate exactly (28 bytes).
    let mut empty_w = BinWriter::new();
    dict.encode_snapshot(&spiller, &mut empty_w).unwrap();
    assert_eq!(dict.estimated_snapshot_bytes(), empty_w.len());

    dict.debit_batch(
        &[
            item(b"quota/a", -500, 0, 1, DICT_DEBIT_FLAG_CREATE_IF_MISSING),
            item(b"quota/b", -300, 0, 2, DICT_DEBIT_FLAG_CREATE_IF_MISSING),
            item(b"quota/a", 120, 0, 3, 0),
        ],
        1000,
        &spiller,
    )
    .unwrap();

    // DictScan sees exact 16-byte QuotaAccountValue previews.
    let mut scan_out = BinWriter::new();
    dict.scan_into_writer(
        b"quota/",
        None,
        10,
        16,
        1001,
        Some(1001),
        &spiller,
        &mut scan_out,
    )
    .unwrap();
    let mut sr = BinReader::new(scan_out.as_slice());
    assert!(sr.read_bool_u8("done").unwrap());
    let _ver = sr.read_u64().unwrap();
    assert_eq!(sr.read_u64().unwrap(), 2);
    assert_eq!(sr.read_u32().unwrap(), 2);
    let k0 = sr.read_bytes_vec().unwrap();
    let _v0 = sr.read_u64().unwrap();
    assert_eq!(sr.read_u64().unwrap(), 16);
    let p0 = sr.read_bytes_vec().unwrap();
    assert_eq!(k0, b"quota/a");
    assert_eq!(
        QuotaAccountValue::decode(&p0).unwrap(),
        QuotaAccountValue::new(380, 120)
    );
    let k1 = sr.read_bytes_vec().unwrap();
    let _v1 = sr.read_u64().unwrap();
    assert_eq!(sr.read_u64().unwrap(), 16);
    let p1 = sr.read_bytes_vec().unwrap();
    assert_eq!(k1, b"quota/b");
    assert_eq!(
        QuotaAccountValue::decode(&p1).unwrap(),
        QuotaAccountValue::new(300, 0)
    );
    sr.finish().unwrap();

    // Snapshot estimate MUST match encoded snapshot length byte-for-byte with dedup entries.
    let est = dict.estimated_snapshot_bytes();
    let frozen = dict.capture_snapshot();
    assert_eq!(frozen.estimated_bytes(), est);
    let mut snap_w = BinWriter::new();
    frozen.encode(&spiller, &mut snap_w).unwrap();
    assert_eq!(snap_w.len(), est);

    // Restore into fresh DictObject and verify dedup_id=3 is STILL deduplicated!
    let restored = DictObject::new(Consistency::Regional, 1);
    let mut rr = BinReader::new(snap_w.as_slice());
    restored.restore_snapshot(&spiller, &mut rr).unwrap();
    rr.finish().unwrap();
    assert_eq!(restored.estimated_snapshot_bytes(), est);
    assert_eq!(restored.debit_dedup_len_for_test(), 3);

    let replay = restored
        .debit_batch(&[item(b"quota/a", 120, 0, 3, 0)], 1002, &spiller)
        .unwrap();
    assert!(replay.outcomes[0].deduplicated);
    assert_eq!(replay.outcomes[0].new_balance, 380);
    assert_eq!(
        read_account(&restored, b"quota/a", &spiller),
        Some(QuotaAccountValue::new(380, 120))
    );

    // Clearing the dict also clears the dedup log.
    restored.clear(1003);
    assert_eq!(restored.debit_dedup_len_for_test(), 0);
}
