use rvisor_infra_log::JobLocation;
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_svid::{DataGrantIssuer, DataGrantKeyPair, DataGrantVerifier};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, DATA_GRANT_OP_DELETE,
    DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrantEntry, GpuKind, HashAlgorithm, HostArch,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaseTerm, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

use super::{
    DEFAULT_DATA_GRANT_TTL_MS, DataGrantIssueError, DataGrantIssueParams, MAX_DATA_GRANT_TTL_MS,
    mint_job_data_grant_from_location, parse_issue_body,
};

const NOW_MS: u64 = 1_750_000_000_000;
const AUDIENCE: &str = "rvisor.test/data";
const WORKER_URI: &str = "spiffe://rvisor.test/region/us-east/worker/w-1";

fn make_issuer() -> (DataGrantIssuer, DataGrantVerifier) {
    let kp = DataGrantKeyPair::generate(7).expect("generate keypair");
    let pub_key = kp.public_key();
    (DataGrantIssuer::new(kp), DataGrantVerifier::new([pub_key]))
}

fn make_location(spiffe_uri: &str, tenant_id: u64, epoch: u64, incarnation: u64) -> JobLocation {
    let job_id = JobId::new(1, 42);
    let create = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id,
        request_id: [0x11; 16],
        manifest_digest: [0; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 1_000,
        memory_mib: 512,
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id,
        environment_id: 0,
        mesh_ids: [0; 4],
        batch_start_deadline_unix_ms: 0,
        attribution_id: [0; 16],
        expected_incarnation: 0,
        origin_request_id: [0; 16],
    };
    let placement = PlacementRecord::assigned(
        job_id,
        9,
        Attempt(1),
        PlacementEpoch(epoch),
        job_id.private_network_id().unwrap(),
        0,
        NOW_MS,
    );
    let worker = WorkerSummary {
        worker_id: 9,
        identity: "worker-raw-id".into(),
        spiffe_uri: spiffe_uri.into(),
        listen_addr: "127.0.0.1:9000".into(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 8_000,
        free_cpu_millis: 7_000,
        total_memory_mib: 16_384,
        free_memory_mib: 15_872,
        reclaimable: false,
        draining: false,
        active_jobs: 1,
    };
    JobLocation {
        shard_id: 1,
        found: true,
        job_id,
        incarnation,
        create_request: Some(create),
        placement: Some(placement),
        worker: Some(worker),
    }
}

#[test]
fn mint_succeeds_sorts_entries_and_verifies() {
    let (issuer, verifier) = make_issuer();
    let loc = make_location(WORKER_URI, 42, 3, 2);
    let params = DataGrantIssueParams {
        audience: None,
        namespace: Some("tenant-42/app".into()),
        ttl_ms: Some(60_000),
        ephemeral_kinds: 1u16 << 3,
        entries: vec![
            DataGrantEntry::new(200, 4, DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE),
            DataGrantEntry::new(100, 3, DATA_GRANT_OP_READ),
        ],
    };

    let issued = mint_job_data_grant_from_location(
        &issuer,
        Some(AUDIENCE),
        DEFAULT_DATA_GRANT_TTL_MS,
        NOW_MS,
        &loc,
        Some(42),
        &params,
    )
    .expect("mint grant");

    assert_eq!(issued.grant.kid, 7);
    assert_eq!(issued.grant.holder, WORKER_URI);
    assert_eq!(issued.grant.audience, AUDIENCE);
    assert_eq!(issued.grant.namespace, "tenant-42/app");
    assert_eq!(issued.grant.incarnation, 2);
    assert_eq!(issued.grant.epoch, PlacementEpoch(3));
    assert_eq!(issued.grant.worker_id, 9);
    assert_eq!(issued.grant.not_after_unix_ms, NOW_MS + 60_000);
    assert_eq!(issued.grant.entries[0].object_id, 100);
    assert_eq!(issued.grant.entries[1].object_id, 200);

    let verified = verifier
        .verify(&issued.signed_bytes, NOW_MS + 1_000)
        .expect("verify minted grant");
    assert_eq!(verified, issued.grant);
}

#[test]
fn mint_fails_closed_when_worker_has_no_spiffe_uri() {
    let (issuer, _) = make_issuer();
    for bad_uri in ["", "worker-9", "9", "spiffe://", "https://rvisor.test/w"] {
        let loc = make_location(bad_uri, 42, 1, 1);
        let err = mint_job_data_grant_from_location(
            &issuer,
            Some(AUDIENCE),
            DEFAULT_DATA_GRANT_TTL_MS,
            NOW_MS,
            &loc,
            Some(42),
            &DataGrantIssueParams::default(),
        )
        .expect_err("must fail closed without valid spiffe:// URI");
        assert!(
            matches!(err, DataGrantIssueError::UnverifiedWorkerIdentity(_)),
            "expected UnverifiedWorkerIdentity for {bad_uri:?}, got {err:?}"
        );
    }
}

#[test]
fn mint_enforces_tenant_isolation_reserved_namespace_and_bounds() {
    let (issuer, _) = make_issuer();
    let loc = make_location(WORKER_URI, 42, 1, 1);

    // Other tenant gets NotFound (no existence leak).
    assert!(matches!(
        mint_job_data_grant_from_location(
            &issuer,
            Some(AUDIENCE),
            DEFAULT_DATA_GRANT_TTL_MS,
            NOW_MS,
            &loc,
            Some(99),
            &DataGrantIssueParams::default(),
        ),
        Err(DataGrantIssueError::NotFound(_))
    ));

    // Reserved namespace refused even for admin.
    let reserved = DataGrantIssueParams {
        namespace: Some("rvisor.system".into()),
        ..DataGrantIssueParams::default()
    };
    assert!(matches!(
        mint_job_data_grant_from_location(
            &issuer,
            Some(AUDIENCE),
            DEFAULT_DATA_GRANT_TTL_MS,
            NOW_MS,
            &loc,
            None,
            &reserved,
        ),
        Err(DataGrantIssueError::Forbidden(_))
    ));

    // Tenant cannot mint for another tenant's namespace.
    let foreign_ns = DataGrantIssueParams {
        namespace: Some("tenant-99".into()),
        ..DataGrantIssueParams::default()
    };
    assert!(matches!(
        mint_job_data_grant_from_location(
            &issuer,
            Some(AUDIENCE),
            DEFAULT_DATA_GRANT_TTL_MS,
            NOW_MS,
            &loc,
            Some(42),
            &foreign_ns,
        ),
        Err(DataGrantIssueError::Forbidden(_))
    ));

    // TTL out of bounds (0 or > MAX_DATA_GRANT_TTL_MS) refused.
    for bad_ttl in [0, MAX_DATA_GRANT_TTL_MS + 1] {
        let p = DataGrantIssueParams {
            ttl_ms: Some(bad_ttl),
            ..DataGrantIssueParams::default()
        };
        assert!(matches!(
            mint_job_data_grant_from_location(
                &issuer,
                Some(AUDIENCE),
                DEFAULT_DATA_GRANT_TTL_MS,
                NOW_MS,
                &loc,
                Some(42),
                &p,
            ),
            Err(DataGrantIssueError::InvalidRequest(_))
        ));
    }

    // Duplicate (object_id, kind) refused.
    let dup = DataGrantIssueParams {
        entries: vec![
            DataGrantEntry::new(5, 4, DATA_GRANT_OP_READ),
            DataGrantEntry::new(5, 4, DATA_GRANT_OP_WRITE),
        ],
        ..DataGrantIssueParams::default()
    };
    assert!(matches!(
        mint_job_data_grant_from_location(
            &issuer,
            Some(AUDIENCE),
            DEFAULT_DATA_GRANT_TTL_MS,
            NOW_MS,
            &loc,
            Some(42),
            &dup,
        ),
        Err(DataGrantIssueError::InvalidRequest(_))
    ));
}

#[test]
fn parse_issue_body_accepts_named_and_numeric_entries() {
    let body = br#"{
        "audience": "rvisor.eu/data",
        "namespace": "tenant-7/sub",
        "ttl_ms": 15000,
        "ephemeral_kinds": 8,
        "entries": [
            {"object_id": 11, "kind": "counter", "ops": ["read", "write"]},
            {"object_id": 22, "kind": 3, "ops": 5}
        ]
    }"#;
    let parsed = parse_issue_body(body).expect("parse valid body");
    assert_eq!(parsed.audience.as_deref(), Some("rvisor.eu/data"));
    assert_eq!(parsed.namespace.as_deref(), Some("tenant-7/sub"));
    assert_eq!(parsed.ttl_ms, Some(15_000));
    assert_eq!(parsed.ephemeral_kinds, 8);
    assert_eq!(
        parsed.entries,
        vec![
            DataGrantEntry::new(11, 4, DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE),
            DataGrantEntry::new(22, 3, DATA_GRANT_OP_READ | DATA_GRANT_OP_DELETE),
        ]
    );
}
