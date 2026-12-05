use rvisor_infra_data::DictDebitStatus;

use super::model::{BillingDebitInput, BillingStoreConfig};
use super::store::{
    BillingStoreBackend, BillingStoreError, BillingStoreHandle, InMemoryBillingStore,
    tenant_account_key,
};

#[test]
fn tenant_account_key_matches_canonical_scheduler_format() {
    assert_eq!(tenant_account_key(10), b"tenant:10");
    assert_eq!(tenant_account_key(42), b"tenant:42");
}

#[test]
fn in_memory_credit_debit_dedup_and_saturating_floor() {
    let store = InMemoryBillingStore::new();

    // Missing account initially.
    assert_eq!(store.query_balance(10).unwrap(), None);

    // Top up 1_000 micro-credits with idempotency key 77.
    let acct = store.credit_tenant(10, 1_000, 77, 1_000).unwrap();
    assert_eq!(acct.balance, 1_000);
    assert_eq!(acct.total_debited, 0);

    // Replaying credit_id 77 is exact-once (no double credit, no duplicate ledger entry).
    let replay = store.credit_tenant(10, 1_000, 77, 1_001).unwrap();
    assert_eq!(replay.balance, 1_000);
    assert_eq!(replay.total_debited, 0);

    // Debit 600 with debit_id 501.
    let mut d1 = BillingDebitInput::compute(600, 2_000);
    d1.job_id = Some("job-1".into());
    d1.cpu_ms = 2_000;
    d1.memory_mib_ms = 1_024_000;
    let out1 = store.record_debit(10, d1.clone(), 501).unwrap();
    assert_eq!(out1.status, DictDebitStatus::Applied);
    assert!(!out1.deduplicated);
    assert!(!out1.crossed_floor);
    assert!(!out1.exhausted);
    assert_eq!(out1.new_balance, 400);
    assert_eq!(out1.actual_debited, 600);
    assert_eq!(out1.total_debited, 600);

    // Replay debit_id 501 -> deduplicated = true, balance unchanged.
    let out1_dup = store.record_debit(10, d1, 501).unwrap();
    assert_eq!(out1_dup.status, DictDebitStatus::Applied);
    assert!(out1_dup.deduplicated);
    assert_eq!(out1_dup.new_balance, 400);
    assert_eq!(out1_dup.total_debited, 600);

    // Saturating debit of 700 clamps to 0 (actual_debited = 400, crossed_floor = true, exhausted = true).
    let mut d2 = BillingDebitInput::compute(700, 3_000);
    d2.cpu_ms = 3_000;
    d2.gpu_ms = 500;
    let out2 = store.record_debit(10, d2, 502).unwrap();
    assert_eq!(out2.status, DictDebitStatus::Applied);
    assert!(!out2.deduplicated);
    assert!(out2.crossed_floor);
    assert!(out2.exhausted);
    assert_eq!(out2.new_balance, 0);
    assert_eq!(out2.actual_debited, 400);
    assert_eq!(out2.total_debited, 1_000);

    // Usage summary reflects exact debits, resources, and live balance 0.
    let summary = store.usage_summary(10, None, None, 9_999).unwrap();
    assert_eq!(summary.tenant_id, "10");
    assert_eq!(summary.period_start_unix_ms, 0);
    assert_eq!(summary.period_end_unix_ms, 9_999);
    assert_eq!(summary.cpu_ms, 5_000);
    assert_eq!(summary.memory_mib_ms, 1_024_000);
    assert_eq!(summary.gpu_ms, 500);
    assert_eq!(summary.total_cost_micros, 1_000);
    assert_eq!(summary.credit_balance_micros, Some(0));

    // Time-windowed usage summary filters strictly to [2500, 4000].
    let windowed = store
        .usage_summary(10, Some(2_500), Some(4_000), 9_999)
        .unwrap();
    assert_eq!(windowed.period_start_unix_ms, 2_500);
    assert_eq!(windowed.period_end_unix_ms, 4_000);
    assert_eq!(windowed.cpu_ms, 3_000);
    assert_eq!(windowed.gpu_ms, 500);
    assert_eq!(windowed.total_cost_micros, 400);
}

#[test]
fn ledger_pagination_time_filtering_and_tenant_isolation() {
    let store = InMemoryBillingStore::new();
    store.credit_tenant(10, 5_000, 1, 1_000).unwrap();
    store
        .record_debit(10, BillingDebitInput::compute(100, 2_000), 2)
        .unwrap();
    store
        .record_debit(10, BillingDebitInput::compute(200, 3_000), 3)
        .unwrap();
    store
        .record_debit(10, BillingDebitInput::compute(300, 4_000), 4)
        .unwrap();

    // Tenant 20 sees empty ledger and None balance.
    let t20 = store.list_ledger(20, None, None, None, 10).unwrap();
    assert!(t20.items.is_empty());
    assert_eq!(t20.next_cursor, None);
    let t20_usage = store.usage_summary(20, None, None, 5_000).unwrap();
    assert_eq!(t20_usage.total_cost_micros, 0);
    assert_eq!(t20_usage.credit_balance_micros, None);

    // Page 1 (limit=2) returns credit-1 and debit-2 with next_cursor="2".
    let page1 = store.list_ledger(10, None, None, None, 2).unwrap();
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page1.items[0].id, "credit-1");
    assert_eq!(page1.items[0].amount_micros, -5_000);
    assert_eq!(page1.items[1].id, "debit-2");
    assert_eq!(page1.items[1].amount_micros, 100);
    assert_eq!(page1.next_cursor.as_deref(), Some("2"));

    // Page 2 (cursor="2", limit=2) returns debit-3 and debit-4 with next_cursor=None.
    let page2 = store
        .list_ledger(10, None, None, page1.next_cursor.as_deref(), 2)
        .unwrap();
    assert_eq!(page2.items.len(), 2);
    assert_eq!(page2.items[0].id, "debit-3");
    assert_eq!(page2.items[1].id, "debit-4");
    assert_eq!(page2.next_cursor, None);

    // Time-filtered ledger returns only [2000, 3000].
    let filtered = store
        .list_ledger(10, Some(2_000), Some(3_000), None, 10)
        .unwrap();
    assert_eq!(filtered.items.len(), 2);
    assert_eq!(filtered.items[0].timestamp_unix_ms, 2_000);
    assert_eq!(filtered.items[1].timestamp_unix_ms, 3_000);

    // Invalid time range and invalid cursor fail with InvalidArgument.
    assert!(matches!(
        store.list_ledger(10, Some(5_000), Some(1_000), None, 10),
        Err(BillingStoreError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.list_ledger(10, None, None, Some("not-a-number"), 10),
        Err(BillingStoreError::InvalidArgument(_))
    ));
}

#[test]
fn credit_admission_gate_respects_config_and_live_balance() {
    // Unenforced handle admits tenants with no account or 0 balance.
    let unenforced = BillingStoreHandle::in_memory();
    assert!(!unenforced.enforce_credit_admission());
    assert_eq!(unenforced.check_credit_admission(10), Ok(()));

    // Enforced handle fails closed when account missing or balance <= 0.
    let enforced = BillingStoreHandle::with_config(
        InMemoryBillingStore::new(),
        BillingStoreConfig {
            enforce_credit_admission: true,
        },
    );
    assert!(enforced.enforce_credit_admission());
    assert_eq!(enforced.check_credit_admission(10), Err(None));

    // Top up -> admitted.
    enforced.credit_tenant(10, 500, 1, 1_000).unwrap();
    assert_eq!(enforced.check_credit_admission(10), Ok(()));

    // Drain to 0 -> refused with Err(Some(0)).
    enforced
        .record_debit(10, BillingDebitInput::compute(500, 2_000), 2)
        .unwrap();
    assert_eq!(enforced.check_credit_admission(10), Err(Some(0)));

    // Top up again -> admitted.
    enforced.credit_tenant(10, 250, 3, 3_000).unwrap();
    assert_eq!(enforced.check_credit_admission(10), Ok(()));
}
