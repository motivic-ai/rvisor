use super::model::MAX_KNOWN_REQUEST_TTL_MS;
use super::registry::sha256;
use super::*;
use crate::router::TenantQuotaMode;
use rvisor_infra_log::JobState;
use rvisor_infra_log::rpc::JobSummary;
use rvisor_protocol::{Attempt, PlacementEpoch};
use rvisor_protocol::{JobId, JobTier};
use std::time::Duration;
use std::time::Instant;

#[test]
fn sha256_matches_nist_fips_180_4_vectors() {
    assert_eq!(
        encode_hex(&sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        encode_hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        encode_hex(&sha256(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn batch_tier_has_its_own_quota_line() {
    let mut rec = TenantRecord::new(10, "acme", TenantQuotaMode::HomeShard);
    assert_eq!(
        rec.quota_for_tier(JobTier::Batch),
        TierQuota::default_batch()
    );
    rec.batch = TierQuota::new(3, 1, 64);
    assert_eq!(rec.quota_for_tier(JobTier::Batch), TierQuota::new(3, 1, 64));
    assert_eq!(rec.quota_for_tier(JobTier::Spot), TierQuota::default_spot());
}

#[test]
fn salted_api_keys_verify_redact_and_revoke() {
    let reg = TenantRegistry::new();
    reg.create_tenant(TenantRecord::new(10, "acme", TenantQuotaMode::HomeShard))
        .unwrap();

    let issued = reg.issue_api_key(10, "prod-key").unwrap();
    assert!(
        rvisor_common::id::validate_opaque_id(
            rvisor_common::id::ID_PREFIX_KEY,
            &issued.metadata.key_id
        )
        .is_ok(),
        "expected canonical key-* id, got {}",
        issued.metadata.key_id
    );
    assert!(issued.plaintext_key.starts_with("rvk_key-"));
    assert!(!format!("{issued:?}").contains(&issued.plaintext_key));

    assert_eq!(reg.authenticate_token(&issued.plaintext_key), Some(10));
    assert_eq!(reg.authenticate_token("rvk_wrong.deadbeef"), None);

    let custom = reg
        .register_api_key(10, "custom-key", "super-secret-custom-token")
        .unwrap();
    assert_eq!(
        reg.authenticate_token("super-secret-custom-token"),
        Some(10)
    );
    assert!(!format!("{custom:?}").contains("super-secret-custom-token"));

    assert!(reg.revoke_api_key(10, &issued.metadata.key_id).unwrap());
    assert_eq!(reg.authenticate_token(&issued.plaintext_key), None);
    assert_eq!(
        reg.authenticate_token("super-secret-custom-token"),
        Some(10)
    );
}

#[test]
fn token_bucket_enforces_burst_refill_and_retry_after() {
    let start = Instant::now();
    let mut bucket = TokenBucket::new(10, 2, start);
    assert!(bucket.try_acquire(start).is_ok());
    assert!(bucket.try_acquire(start).is_ok());
    let (secs, ms) = bucket.try_acquire(start).unwrap_err();
    assert!(secs >= 1);
    assert!((90..=110).contains(&ms), "expected ~100ms, got {ms}ms");

    // After 100ms at 10/s, 1 token has refilled.
    let later = start + Duration::from_millis(100);
    assert!(bucket.try_acquire(later).is_ok());
    assert!(bucket.try_acquire(later).is_err());
}

#[test]
fn quotas_enforce_per_tier_skip_idempotent_retries_and_release_on_exit() {
    let reg = TenantRegistry::new();
    let mut tenant = TenantRecord::new(7, "quota-test", TenantQuotaMode::HomeShard);
    tenant.on_demand = TierQuota::new(2, 100, 1024);
    tenant.spot = TierQuota::new(1, 100, 512);
    reg.create_tenant(tenant).unwrap();

    let req1 = [1u8; 16];
    let req2 = [2u8; 16];
    let req3 = [3u8; 16];
    let req_spot1 = [4u8; 16];
    let req_spot2 = [5u8; 16];

    // Create two 512 MiB on-demand jobs -> fills both count (2/2) and memory (1024/1024).
    let r1 = reg
        .try_reserve_create(
            7,
            0,
            req1,
            JobTier::OnDemand,
            512,
            99_999,
            3,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    r1.commit(JobId::new(0, 1), false);

    let r2 = reg
        .try_reserve_create(
            7,
            0,
            req2,
            JobTier::OnDemand,
            512,
            99_999,
            3,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    r2.commit(JobId::new(0, 2), false);

    // Idempotent retry of req1 MUST succeed without being rejected or double-charged!
    let retry = reg
        .try_reserve_create(
            7,
            0,
            req1,
            JobTier::OnDemand,
            512,
            99_999,
            3,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    retry.commit(JobId::new(0, 1), true);

    // Third on-demand job rejected with ConcurrentJobsExceeded.
    let live_both = vec![
        JobSummary {
            job_id: JobId::new(0, 1),
            tenant_id: 7,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state: JobState::Running,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: String::new(),
            exit_code: None,
            exit_reason: None,
        },
        JobSummary {
            job_id: JobId::new(0, 2),
            tenant_id: 7,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state: JobState::Running,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: String::new(),
            exit_code: None,
            exit_reason: None,
        },
    ];
    let denied = reg.try_reserve_create(
        7,
        0,
        req3,
        JobTier::OnDemand,
        256,
        99_999,
        3,
        1_000,
        || Some(live_both.clone()),
        |_| None,
    );
    assert!(matches!(
        denied,
        Err(QuotaDenial::ConcurrentJobsExceeded {
            current: 2,
            limit: 2,
            ..
        })
    ));

    // Spot tier has its own independent quota!
    let rs1 = reg
        .try_reserve_create(
            7,
            0,
            req_spot1,
            JobTier::Spot,
            512,
            99_999,
            3,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    rs1.commit(JobId::new(0, 3), false);

    // Second spot job exceeds spot quota (1/1).
    assert!(matches!(
        reg.try_reserve_create(
            7,
            0,
            req_spot2,
            JobTier::Spot,
            256,
            99_999,
            3,
            1_000,
            || None,
            |_| None
        ),
        Err(QuotaDenial::ConcurrentJobsExceeded {
            tier: JobTier::Spot,
            ..
        })
    ));

    // Once job 0:1 transitions to Exited in the shard log, on-demand job 3 succeeds!
    let after_exit = vec![
        JobSummary {
            job_id: JobId::new(0, 1),
            tenant_id: 7,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state: JobState::Exited,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: String::new(),
            exit_code: Some(0),
            exit_reason: None,
        },
        JobSummary {
            job_id: JobId::new(0, 2),
            tenant_id: 7,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            tier: JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state: JobState::Running,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            control_endpoint: String::new(),
            exit_code: None,
            exit_reason: None,
        },
    ];
    let r3 = reg
        .try_reserve_create(
            7,
            0,
            req3,
            JobTier::OnDemand,
            512,
            99_999,
            3,
            1_000,
            || Some(after_exit.clone()),
            |_| None,
        )
        .expect("quota should be released after job 0:1 exited");
    r3.commit(JobId::new(0, 4), false);
}

#[test]
fn reconcile_shard_with_gen_preserves_newer_concurrent_commits_against_aba() {
    let reg = TenantRegistry::new();
    let mut t = TenantRecord::new(42, "aba-co", TenantQuotaMode::HomeShard);
    t.on_demand = TierQuota {
        max_concurrent_jobs: 2,
        max_create_rate_per_sec: 1000,
        burst_override: None,
        max_memory_mib: 4096,
    };
    reg.create_tenant(t).unwrap();

    let r1 = reg
        .try_reserve_create(
            42,
            0,
            [1u8; 16],
            JobTier::OnDemand,
            512,
            99_999,
            1,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    r1.commit(JobId::new(0, 1), false);

    // Snapshot generation BEFORE concurrent job 2 commits (simulating a stale
    // `list_jobs_for_shard` snapshot taken concurrently with a new create, B8).
    let stale_gen = reg.current_commit_gen();

    let r2 = reg
        .try_reserve_create(
            42,
            0,
            [2u8; 16],
            JobTier::OnDemand,
            512,
            99_999,
            1,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    r2.commit(JobId::new(0, 2), false);

    // Stale snapshot only contains job 0:1 -> MUST preserve newer job 0:2!
    let stale_snapshot = vec![JobSummary {
        job_id: JobId::new(0, 1),
        tenant_id: 42,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        tier: JobTier::OnDemand,
        preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
        cpu_millis: 1000,
        memory_mib: 512,
        state: JobState::Running,
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        control_endpoint: String::new(),
        exit_code: None,
        exit_reason: None,
    }];
    reg.reconcile_shard_with_gen(0, &stale_snapshot, stale_gen, 1_000, |_| None);

    let snap = reg.quota_snapshot(42, &[0]).unwrap();
    assert_eq!(
        snap.on_demand.total_active_jobs, 2,
        "stale snapshot MUST NOT evict concurrently committed job 0:2"
    );
    assert_eq!(snap.on_demand.total_active_memory_mib, 1024);

    // A 3rd create MUST still be denied because 2/2 are active!
    assert!(matches!(
        reg.try_reserve_create(
            42,
            0,
            [3u8; 16],
            JobTier::OnDemand,
            512,
            99_999,
            1,
            1_000,
            || None,
            |_| None,
        ),
        Err(QuotaDenial::ConcurrentJobsExceeded {
            current: 2,
            limit: 2,
            ..
        })
    ));

    // Reconciling with a FRESH generation captured AFTER job 0:2 committed DOES evict
    // job 0:2 if the shard log no longer reports it as live.
    let fresh_gen = reg.current_commit_gen();
    reg.reconcile_shard_with_gen(0, &stale_snapshot, fresh_gen, 1_000, |_| None);
    let snap2 = reg.quota_snapshot(42, &[0]).unwrap();
    assert_eq!(snap2.on_demand.total_active_jobs, 1);
}

#[test]
fn dual_rate_limit_is_atomic_and_does_not_starve_on_demand_when_spot_throttled() {
    let reg = TenantRegistry::new();
    let mut t = TenantRecord::new(55, "atomic-rl", TenantQuotaMode::HomeShard);
    // Global allows burst=2; spot allows burst=1; on-demand allows burst=2.
    t.global_rate_limit = Some((1, 2));
    t.spot = TierQuota {
        max_concurrent_jobs: 10,
        max_create_rate_per_sec: 1,
        burst_override: Some(1),
        max_memory_mib: 8192,
    };
    t.on_demand = TierQuota {
        max_concurrent_jobs: 10,
        max_create_rate_per_sec: 1,
        burst_override: Some(2),
        max_memory_mib: 8192,
    };
    reg.create_tenant(t).unwrap();

    // 1st spot succeeds (global: 2->1, spot: 1->0).
    let s1 = reg
        .try_reserve_create(
            55,
            0,
            [10u8; 16],
            JobTier::Spot,
            128,
            99_999,
            1,
            1_000,
            || None,
            |_| None,
        )
        .unwrap();
    s1.commit(JobId::new(0, 1), false);

    // Hammer 5 throttled spot creates -> spot is empty, MUST NOT drain the remaining
    // global token (M4)!
    for i in 11..=15u8 {
        assert!(matches!(
            reg.try_reserve_create(
                55,
                0,
                [i; 16],
                JobTier::Spot,
                128,
                99_999,
                1,
                1_000,
                || None,
                |_| None,
            ),
            Err(QuotaDenial::RateLimited {
                tier: JobTier::Spot,
                ..
            })
        ));
    }

    // Immediate on-demand create MUST succeed because the global token was not drained!
    let od1 = reg
        .try_reserve_create(
            55,
            0,
            [20u8; 16],
            JobTier::OnDemand,
            128,
            99_999,
            1,
            1_000,
            || None,
            |_| None,
        )
        .expect("on-demand must not be starved by rejected spot calls");
    od1.commit(JobId::new(0, 2), false);
}

#[test]
fn cold_start_reconciliation_inflight_retry_and_known_request_ttl_cap() {
    let reg = TenantRegistry::new();
    let mut t = TenantRecord::new(66, "m5-quota", TenantQuotaMode::HomeShard);
    t.on_demand = TierQuota {
        max_concurrent_jobs: 1,
        max_create_rate_per_sec: 1000,
        burst_override: None,
        max_memory_mib: 1024,
    };
    reg.create_tenant(t).unwrap();

    // M5.1: Cold-start API front reconciles live shard jobs once on first create!
    let preexisting = vec![JobSummary {
        job_id: JobId::new(0, 1),
        tenant_id: 66,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        tier: JobTier::OnDemand,
        preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
        cpu_millis: 1000,
        memory_mib: 512,
        state: JobState::Running,
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        control_endpoint: String::new(),
        exit_code: None,
        exit_reason: None,
    }];
    let denied = reg.try_reserve_create(
        66,
        0,
        [1u8; 16],
        JobTier::OnDemand,
        256,
        99_999,
        1,
        1_000,
        || Some(preexisting.clone()),
        |_| None,
    );
    assert!(
        matches!(
            denied,
            Err(QuotaDenial::ConcurrentJobsExceeded {
                current: 1,
                limit: 1,
                ..
            })
        ),
        "cold-start reconciliation must observe pre-existing shard job: {:?}",
        denied.err()
    );

    // M5.2: Concurrent in-flight identical request_id retry is not rejected as quota_exceeded!
    let reg2 = TenantRegistry::new();
    let mut t2 = TenantRecord::new(67, "inflight", TenantQuotaMode::HomeShard);
    t2.on_demand = TierQuota {
        max_concurrent_jobs: 1,
        max_create_rate_per_sec: 1000,
        burst_override: None,
        max_memory_mib: 1024,
    };
    reg2.create_tenant(t2).unwrap();

    let inflight_req = [0xAA; 16];
    let r1 = reg2
        .try_reserve_create(
            67,
            0,
            inflight_req,
            JobTier::OnDemand,
            512,
            u64::MAX, // M5.3: u64::MAX deadline must be clamped to bounded TTL
            1,
            5_000,
            || Some(Vec::new()),
            |_| None,
        )
        .unwrap();
    // While r1 is uncommitted (in-flight), identical request_id passes as idempotent retry...
    let r1_dup = reg2
        .try_reserve_create(
            67,
            0,
            inflight_req,
            JobTier::OnDemand,
            512,
            u64::MAX,
            1,
            5_000,
            || Some(Vec::new()),
            |_| None,
        )
        .expect("in-flight retry of same request_id must not hit 403 quota_exceeded");
    // ...while a DIFFERENT request_id is rejected at 1/1!
    assert!(matches!(
        reg2.try_reserve_create(
            67,
            0,
            [0xBB; 16],
            JobTier::OnDemand,
            512,
            99_999,
            1,
            5_000,
            || Some(Vec::new()),
            |_| None,
        ),
        Err(QuotaDenial::ConcurrentJobsExceeded {
            current: 1,
            limit: 1,
            ..
        })
    ));
    r1.commit(JobId::new(0, 1), false);
    r1_dup.commit(JobId::new(0, 1), true);

    // M5.3: Verify deadline was clamped so advancing past MAX_KNOWN_REQUEST_TTL_MS prunes it.
    {
        let guard = reg2.accounting.lock().unwrap();
        let entry = guard
            .known_requests
            .get(&(0, 67, inflight_req))
            .expect("known request recorded");
        assert!(
            entry.deadline_unix_ms <= 5_000 + MAX_KNOWN_REQUEST_TTL_MS,
            "u64::MAX deadline must be clamped"
        );
    }
    reg2.reconcile_shard(0, &[], 5_000 + MAX_KNOWN_REQUEST_TTL_MS + 1, |_| None);
    {
        let guard = reg2.accounting.lock().unwrap();
        assert!(!guard.known_requests.contains_key(&(0, 67, inflight_req)));
    }
}

#[test]
fn custom_rvk_prefixed_key_is_not_shadowed_by_structured_lookup() {
    let reg = TenantRegistry::new();
    reg.create_tenant(TenantRecord::new(
        88,
        "custom-rvk",
        TenantQuotaMode::HomeShard,
    ))
    .unwrap();
    let custom_with_prefix = "rvk_custom_not_structured.secret_suffix";
    reg.register_api_key(88, "legacy-rvk", custom_with_prefix)
        .unwrap();
    assert_eq!(reg.authenticate_token(custom_with_prefix), Some(88));
}
