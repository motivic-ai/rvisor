use super::*;

#[test]
fn decision_trace_binary_and_json_roundtrip() {
    let mut rej = StageRejectionCounts::default();
    rej.record(FilterReject::OnDemandTierExcludesReclaimable);
    rej.record(FilterReject::InsufficientCapacity);
    for reject in [
        FilterReject::VividUnavailable,
        FilterReject::VividLazyMemoryUnavailable,
    ] {
        assert_eq!(FilterReject::from_code(reject.code()), Some(reject));
        rej.record(reject);
    }
    rej.record(FilterReject::VividLazyMemoryUnavailable);
    let trace = BatchDecisionTrace {
        schema_version: DECISION_TRACE_SCHEMA_VERSION,
        batch_id: 99,
        plugin_name: "pack".to_owned(),
        plugin_version: 2,
        seed: 12345,
        worker_count: 10,
        request_count: 1,
        placed_count: 1,
        fallback_count: 0,
        fuel_budget: 50_000_000,
        fuel_consumed: 4_200,
        copy_latency_ns: 1_500,
        plugin_latency_ns: 3_100,
        validate_latency_ns: 400,
        total_latency_ns: 5_000,
        batch_fallback_reason: FallbackReason::None,
        requests: vec![RequestDecisionTrace {
            request_index: 0,
            job_id: JobId::new(1, 7),
            candidates_evaluated: 10,
            stage_rejections: rej,
            chosen_worker_id: Some(42),
            affinity_tier: AffinityTier::Vpc,
            score: 987_654,
            fallback_reason: FallbackReason::None,
        }],
    };

    let bin = trace.encode();
    let decoded = BatchDecisionTrace::decode(&bin).expect("decode trace");
    assert_eq!(decoded, trace);

    let json = trace.to_json();
    assert!(json.contains("\"plugin_name\":\"pack\""));
    assert!(json.contains("\"job_id\":\"job-000g000000000007\""));
    assert_eq!(
        "job-000g000000000007".parse::<JobId>().ok(),
        Some(JobId::new(1, 7))
    );
    assert!(json.contains("\"fuel_consumed\":4200"));
    assert!(json.contains("\"affinity_tier\":\"vpc\""));
    assert!(json.contains("\"job_tier\":1"));
    assert!(json.contains("\"vivid\":1"));
    assert!(json.contains("\"vivid_lazy_memory\":2"));
    assert!(json.contains("\"chosen_worker_id\":\"worker-000000000001a\""));

    // Trailing bytes rejected.
    let mut with_trailing = bin.clone();
    with_trailing.extend_from_slice(&[0xAA, 0xBB]);
    assert_eq!(
        BatchDecisionTrace::decode(&with_trailing),
        Err(TraceDecodeError::TrailingBytes(2))
    );

    // Invalid AffinityTier discriminant (>= 5) rejected.
    // In the single request record, affinity_tier sits 11 bytes before the end:
    // affinity_tier (1 B) + score (8 B) + fallback (2 B) = 11 bytes.
    let aff_pos = bin.len() - 11;
    let mut bad_aff = bin;
    bad_aff[aff_pos] = 5;
    assert_eq!(
        BatchDecisionTrace::decode(&bad_aff),
        Err(TraceDecodeError::InvalidDiscriminant("affinity_tier", 5))
    );
}
