use super::*;

#[test]
fn billing_queries_validate_time_ranges_and_encode_paths() {
    assert_eq!(
        BillingUsageQuery::new().to_path().unwrap(),
        "/v1/billing/usage"
    );
    assert_eq!(
        BillingUsageQuery::new()
            .with_start_unix_ms(100)
            .with_end_unix_ms(200)
            .to_path()
            .unwrap(),
        "/v1/billing/usage?start_unix_ms=100&end_unix_ms=200"
    );
    assert!(
        BillingUsageQuery::new()
            .with_start_unix_ms(201)
            .with_end_unix_ms(200)
            .to_path()
            .is_err()
    );

    assert_eq!(
        BillingLedgerQuery::new()
            .with_cursor("c/1")
            .with_limit(50)
            .with_start_unix_ms(10)
            .with_end_unix_ms(20)
            .to_path()
            .unwrap(),
        "/v1/billing/ledger?cursor=c%2F1&limit=50&start_unix_ms=10&end_unix_ms=20"
    );
    assert!(
        BillingLedgerQuery::new()
            .with_start_unix_ms(30)
            .with_end_unix_ms(20)
            .to_path()
            .is_err()
    );
}

#[test]
fn billing_usage_and_ledger_round_trip_json() {
    let usage = BillingUsageSummary {
        tenant_id: "ws-0001".into(),
        period_start_unix_ms: 1_700_000_000_000,
        period_end_unix_ms: 1_700_086_400_000,
        cpu_ms: 120_000,
        memory_mib_ms: 512_000,
        gpu_ms: 0,
        egress_bytes: 1_048_576,
        storage_gib_hours: 2.5,
        total_cost_micros: 42_500,
        credit_balance_micros: Some(-10_000),
    };
    let raw = usage.to_json_string();
    assert_eq!(BillingUsageSummary::from_json_str(&raw).unwrap(), usage);

    let entry = BillingDebitEntry {
        id: "deb-001".into(),
        job_id: Some("job-0000000000000001".into()),
        resource: "cpu".into(),
        quantity: 60.0,
        unit: "vcpu-seconds".into(),
        amount_micros: 1_500,
        timestamp_unix_ms: 1_700_000_123_000,
    };
    let ledger = BillingLedgerResponse {
        items: vec![entry],
        next_cursor: Some("next-1".into()),
    };
    let ledger_raw = ledger.to_json_string();
    assert_eq!(
        BillingLedgerResponse::from_json_str(&ledger_raw).unwrap(),
        ledger
    );
}
