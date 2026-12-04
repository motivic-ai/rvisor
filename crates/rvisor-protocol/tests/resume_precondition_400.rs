#![forbid(unsafe_code)]

use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
    JobId, JobKind, JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION, WireError,
};

fn base_resume_request() -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: [0x11; 16],
        manifest_digest: [0x22; 32],
        spec_digest: [0x33; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
            false,
        ),
        policy_id: 7,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::new(1, 9),
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 5,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn base_create_request() -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: [0x11; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [0x33; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            true,
        )
        .with_sensitive(true),
        policy_id: 7,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

#[test]
fn resume_precondition_fields_round_trip_in_fixed_256_byte_layout() {
    let req = base_resume_request();
    assert_eq!(req.validate(), Ok(()));

    let wire = req.encode().expect("valid resume precondition record");
    assert_eq!(wire.len(), JobCreateRequest::WIRE_LEN);
    assert_eq!(JobCreateRequest::WIRE_LEN, 256);
    assert_eq!(&wire[160..168], &5u64.to_le_bytes());
    assert!(wire[168..256].iter().all(|&b| b == 0));

    let decoded = JobCreateRequest::decode(&wire).expect("decode resume precondition record");
    assert_eq!(decoded, req);
    assert_eq!(decoded.expected_incarnation, 5);

    let mut legacy = req;
    legacy.expected_incarnation = 0;
    let legacy_wire = legacy.encode().unwrap();
    assert!(legacy_wire[160..256].iter().all(|&b| b == 0));
    assert_eq!(JobCreateRequest::decode(&legacy_wire).unwrap(), legacy);
}

#[test]
fn create_mode_rejects_expected_incarnation() {
    let mut req = base_create_request();
    req.expected_incarnation = 1;
    assert!(matches!(req.validate(), Err(WireError::InvalidField(_))));
    assert!(matches!(req.encode(), Err(WireError::InvalidField(_))));

    let mut wire = base_create_request().encode().unwrap();
    wire[160..168].copy_from_slice(&1u64.to_le_bytes());
    assert!(matches!(
        JobCreateRequest::decode(&wire),
        Err(WireError::InvalidField(_))
    ));
}

#[test]
fn bit_3_is_refused_and_a_resume_carries_the_other_flags() {
    for req in [base_resume_request(), base_create_request()] {
        let mut wire = req.encode().unwrap();
        assert_eq!(wire[112] & 8, 0);
        wire[112] |= 8;
        assert_eq!(
            JobCreateRequest::decode(&wire),
            Err(WireError::NonZeroReserved("create_flags"))
        );
        for bit4 in [0, 16] {
            let flags = req.flags.with_claims_manifest(bit4 != 0);
            assert_eq!(flags.for_resume().raw(), req.flags.raw() | 1 | bit4);
        }
    }
}

#[test]
fn trailing_reserved_bytes_must_remain_zero() {
    let wire = base_resume_request().encode().unwrap();
    for idx in [149usize, 151, 172, 175] {
        let mut dirty = wire;
        dirty[idx] = 0x01;
        assert_eq!(
            JobCreateRequest::decode(&dirty),
            Err(WireError::NonZeroReserved("create_record.reserved")),
            "reserved byte {idx} must be rejected"
        );
    }
}
