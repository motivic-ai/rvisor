#![forbid(unsafe_code)]

use rvisor_protocol::{
    AdmitDecision, AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CancelRequest,
    CancelResponse, CancelStatus, CreateFlags, CreateMode, DrainRequest, DrainResponse, ExitReason,
    ExitRecord, ExitReport, FrameHeader, GpuClass, GpuSlotClass, HashAlgorithm, HostArch,
    HostProbe, JobCreateRequest, JobId, JobKind, JobLimits, JobRuntime, JobTier, JoinRequest,
    JoinResponse, LeaderTerm, LeaseTerm, LifecycleEvent, MAX_AGENT_INFO_STRING_LEN,
    MAX_FRAME_PAYLOAD_LEN, MAX_MESH_MEMBERSHIPS, MAX_QUIESCE_TIMEOUT_MS, MESH_ID_BIT,
    MIN_SUPPORTED_RECORD_VERSION, PROTOCOL_VERSION, PlacementEpoch, PlacementKind, PlacementRecord,
    PreemptionOutcome, RECORD_VERSION, ReadyOutcome, RefusalReason, RuntimeControlMessage,
    RuntimeSnapshot, RuntimeSnapshotCommitted, RuntimeStartColdBoot, RuntimeStartFromManifest,
    RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts, SpawnAdmitReply, SpawnBatch,
    SpawnItem, SpawnMode, SpawnReadyEvent, SpawnSource, TerminateRequest, TerminateResponse,
    TerminateStatus, WireError, WorkerMessage, canonical_mesh_ids, deterministic_cron_firing_id,
    is_supported_record_version, is_supported_version, negotiate_protocol_version,
    validate_mesh_ids,
};

#[test]
fn create_record_fixed_256_bytes_and_flags() {
    assert_eq!(JobCreateRequest::WIRE_LEN, 256);
    assert_eq!(MAX_MESH_MEMBERSHIPS, 4);
    assert!(is_supported_version(PROTOCOL_VERSION));
    assert!(!is_supported_version(0));
    assert!(!is_supported_version(PROTOCOL_VERSION + 1));

    let flags = CreateFlags::new(
        CreateMode::Create,
        JobTier::Spot,
        PreemptionOutcome::Stop,
        true,
    );
    assert_eq!(flags.mode(), CreateMode::Create);
    assert_eq!(flags.tier().unwrap(), JobTier::Spot);
    assert_eq!(flags.preemption_outcome().unwrap(), PreemptionOutcome::Stop);
    assert!(flags.region_pinned());

    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 7,
        tenant_id: 42,
        request_id: [0xAB; 16],
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 2000,
        memory_mib: 512,
        deadline_unix_ms: 1_800_000_000_000,
        flags,
        policy_id: 99,
        affinity_hint: AffinityHint {
            worker_id: 123,
            az_id: 4,
            region_id: 2,
            flags: 1,
        },
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 17,
        mesh_ids: [MESH_ID_BIT | 1, MESH_ID_BIT | 2, 0, 0],
        attribution_id: [0xCD; 16],
        origin_request_id: [0; 16],
    };

    let bytes = req.encode().unwrap();
    assert_eq!(bytes.len(), 256);
    assert_eq!(JobCreateRequest::decode(&bytes).unwrap(), req);

    // The on-demand tier keeps discriminant 0 and stays the default.
    assert_eq!(JobTier::OnDemand as u8, 0);
    assert_eq!(JobTier::default(), JobTier::OnDemand);

    // Byte 3 is the job kind: Sandbox encodes as 0, ImageBuild as 1, and unknown kinds are refused.
    assert_eq!(bytes[3], JobKind::Sandbox as u8);
    assert_eq!(
        JobCreateRequest::decode(&bytes).unwrap().kind,
        JobKind::Sandbox
    );
    assert_eq!(JobKind::ImageBuild as u8, 1);
    assert_eq!(JobKind::RESERVED_IMAGE_BUILD, JobKind::ImageBuild as u8);
    let mut build_req = req;
    build_req.kind = JobKind::ImageBuild;
    let build_bytes = build_req.encode().unwrap();
    assert_eq!(build_bytes[3], JobKind::ImageBuild as u8);
    assert_eq!(JobCreateRequest::decode(&build_bytes).unwrap(), build_req);

    let mut unknown_kind = bytes;
    unknown_kind[3] = 4;
    assert_eq!(
        JobCreateRequest::decode(&unknown_kind),
        Err(WireError::InvalidDiscriminant {
            field: "create_record.kind",
            value: 4
        })
    );

    // Resume record must carry a non-zero JobId; Create must carry zero.
    let mut bad = req;
    bad.job_id = JobId::new(1, 5);
    assert!(matches!(bad.encode(), Err(WireError::InvalidField(_))));

    let mut resume = bad;
    resume.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    let rbytes = resume.encode().unwrap();
    assert_eq!(JobCreateRequest::decode(&rbytes).unwrap(), resume);

    // Byte 146 is the runtime: `rvisor` (0), `bare` (1), `vivid` (2), and anything else is refused.
    assert_eq!(rbytes[146], JobRuntime::Warden as u8);
    assert_eq!(JobRuntime::Warden as u8, 0);
    assert_eq!(JobRuntime::Bare as u8, 1);
    assert_eq!(JobRuntime::Vivid as u8, 2);
    assert_eq!(JobRuntime::default(), JobRuntime::Warden);
    assert_eq!(JobRuntime::Warden.as_str(), "warden");
    assert_eq!(JobRuntime::Bare.as_str(), "bare");
    assert_eq!(JobRuntime::Vivid.as_str(), "vivid");
    // A vivid job has a snapshot, so it round-trips as a create and as a resume.
    for vivid_bytes in [bytes, rbytes] {
        let mut vivid_bytes = vivid_bytes;
        vivid_bytes[146] = JobRuntime::Vivid as u8;
        let vivid = JobCreateRequest::decode(&vivid_bytes).unwrap();
        assert_eq!(vivid.runtime, JobRuntime::Vivid);
        assert_eq!(vivid.encode().unwrap(), vivid_bytes);
    }
    for value in [3u8, 0x7F, 0xFF] {
        let mut unknown_runtime = rbytes;
        unknown_runtime[146] = value;
        assert_eq!(
            JobCreateRequest::decode(&unknown_runtime),
            Err(WireError::InvalidDiscriminant {
                field: "create_record.runtime",
                value: u64::from(value)
            })
        );
    }

    // A bare job starts from a spec blob only and cannot be checkpointed: it round-trips as a
    // create without a manifest and with `PreemptionOutcome::Terminate`, and is refused on both
    // encode and decode as a resume, with a manifest, or with `Move`/`Stop` preemption outcomes.
    let mut bare = req;
    bare.runtime = JobRuntime::Bare;
    bare.manifest_digest = [0u8; 32];
    bare.flags = CreateFlags::new(
        CreateMode::Create,
        JobTier::Spot,
        PreemptionOutcome::Terminate,
        true,
    );
    let bare_bytes = bare.encode().unwrap();
    assert_eq!(bare_bytes[146], JobRuntime::Bare as u8);
    assert_eq!(JobCreateRequest::decode(&bare_bytes).unwrap(), bare);
    let mut bare_manifest = bare;
    bare_manifest.manifest_digest = [0x11; 32];
    assert!(matches!(
        bare_manifest.encode(),
        Err(WireError::InvalidField(_))
    ));
    let mut bare_resume = resume;
    bare_resume.runtime = JobRuntime::Bare;
    bare_resume.manifest_digest = [0u8; 32];
    assert!(matches!(
        bare_resume.encode(),
        Err(WireError::InvalidField(_))
    ));
    let mut decoded_bare_resume = rbytes;
    decoded_bare_resume[146] = JobRuntime::Bare as u8;
    assert!(matches!(
        JobCreateRequest::decode(&decoded_bare_resume),
        Err(WireError::InvalidField(_))
    ));
    let mut decoded_bare_manifest = bytes;
    decoded_bare_manifest[146] = JobRuntime::Bare as u8;
    assert!(matches!(
        JobCreateRequest::decode(&decoded_bare_manifest),
        Err(WireError::InvalidField(_))
    ));

    // Reserved bytes must be zero.
    for idx in [149usize, 150, 151, 172, 175] {
        let mut dirty = rbytes;
        dirty[idx] = 1;
        assert_eq!(
            JobCreateRequest::decode(&dirty),
            Err(WireError::NonZeroReserved("create_record.reserved")),
            "reserved byte {idx}"
        );
    }
}

#[test]
fn bare_runtime_requires_terminate_preemption_outcome() {
    let base = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Bare,
        shape_class: 1,
        tenant_id: 0,
        request_id: [0x5A; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: 1_800_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };

    // Bare + Terminate round-trips cleanly across tiers.
    for (tier, batch_deadline) in [
        (JobTier::OnDemand, 0),
        (JobTier::Spot, 0),
        (JobTier::Batch, 1_800_000_060_000),
    ] {
        let mut req = base;
        req.flags = CreateFlags::new(
            CreateMode::Create,
            tier,
            PreemptionOutcome::Terminate,
            false,
        );
        req.batch_start_deadline_unix_ms = batch_deadline;
        let bytes = req.encode().unwrap();
        assert_eq!(JobCreateRequest::decode(&bytes).unwrap(), req);
    }

    // Bare + Move or Stop fails both encode() and decode() with InvalidField.
    let expected_err = WireError::InvalidField(
        "a bare job cannot be checkpointed; preemption_outcome must be terminate",
    );
    for outcome in [PreemptionOutcome::Move, PreemptionOutcome::Stop] {
        for tier in [JobTier::OnDemand, JobTier::Spot] {
            let mut req = base;
            req.flags = CreateFlags::new(CreateMode::Create, tier, outcome, false);
            assert_eq!(req.encode(), Err(expected_err.clone()));

            // Hand-crafted wire bytes: encode a valid Rvisor record with the same flags and
            // patch byte 146 (runtime) to Bare.
            let mut rvisor_req = req;
            rvisor_req.runtime = JobRuntime::Warden;
            let mut wire = rvisor_req.encode().unwrap();
            assert_eq!(JobCreateRequest::decode(&wire).unwrap(), rvisor_req);
            wire[146] = JobRuntime::Bare as u8;
            assert_eq!(JobCreateRequest::decode(&wire), Err(expected_err.clone()));
        }
    }

    // Rvisor continues to accept all PreemptionOutcome variants.
    for outcome in [
        PreemptionOutcome::Move,
        PreemptionOutcome::Stop,
        PreemptionOutcome::Terminate,
    ] {
        let mut req = base;
        req.runtime = JobRuntime::Warden;
        req.flags = CreateFlags::new(CreateMode::Create, JobTier::Spot, outcome, false);
        let bytes = req.encode().unwrap();
        assert_eq!(JobCreateRequest::decode(&bytes).unwrap(), req);
    }
}

fn compute_request(
    kind: JobKind,
    tier: JobTier,
    batch_start_deadline_unix_ms: u64,
) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind,
        runtime: JobRuntime::Warden,
        shape_class: 3,
        tenant_id: 9,
        request_id: [0x5A; 16],
        manifest_digest: [0x33; 32],
        spec_digest: [0x44; 32],
        cpu_millis: 1000,
        memory_mib: 256,
        deadline_unix_ms: 1_800_000_000_000,
        flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Stop, false),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

#[test]
fn compute_kinds_round_trip_and_unknown_kinds_are_refused() {
    assert_eq!(JobKind::Function as u8, 2);
    assert_eq!(JobKind::Workflow as u8, 3);
    for kind in [
        JobKind::Sandbox,
        JobKind::ImageBuild,
        JobKind::Function,
        JobKind::Workflow,
    ] {
        let req = compute_request(kind, JobTier::Spot, 0);
        let bytes = req.encode().unwrap();
        assert_eq!(bytes[3], kind as u8);
        assert_eq!(JobKind::from_u8(kind as u8), Ok(kind));
        assert_eq!(JobCreateRequest::decode(&bytes).unwrap(), req);
    }
    let bytes = compute_request(JobKind::Function, JobTier::Spot, 0)
        .encode()
        .unwrap();
    for v in [4u8, 0x7F, 0xFF] {
        let mut b = bytes;
        b[3] = v;
        assert_eq!(
            JobCreateRequest::decode(&b),
            Err(WireError::InvalidDiscriminant {
                field: "create_record.kind",
                value: u64::from(v)
            })
        );
    }
}

#[test]
fn batch_tier_carries_a_wall_clock_start_deadline_at_bytes_152_to_160() {
    assert_eq!(JobTier::Batch as u8, 2);
    assert!(!JobTier::OnDemand.is_reclaimable());
    assert!(JobTier::Spot.is_reclaimable());
    assert!(JobTier::Batch.is_reclaimable());

    let deadline = 1_800_000_123_456u64;
    let req = compute_request(JobKind::Workflow, JobTier::Batch, deadline);
    let bytes = req.encode().unwrap();
    assert_eq!(bytes.len(), JobCreateRequest::WIRE_LEN);
    assert_eq!(bytes[113], JobTier::Batch as u8);
    assert_eq!(&bytes[152..160], &deadline.to_le_bytes());
    assert!(
        bytes[147..152]
            .iter()
            .chain(&bytes[160..256])
            .all(|&b| b == 0)
    );
    let decoded = JobCreateRequest::decode(&bytes).unwrap();
    assert_eq!(decoded, req);
    assert_eq!(decoded.flags.tier(), Ok(JobTier::Batch));

    // Batch needs a start deadline.
    let no_deadline = compute_request(JobKind::Workflow, JobTier::Batch, 0);
    assert!(matches!(
        no_deadline.encode(),
        Err(WireError::InvalidField(_))
    ));
    let mut b = bytes;
    b[152..160].fill(0);
    assert!(matches!(
        JobCreateRequest::decode(&b),
        Err(WireError::InvalidField(_))
    ));

    // Every other tier must leave it zero, on encode and on decode.
    for tier in [JobTier::OnDemand, JobTier::Spot] {
        let bad = compute_request(JobKind::Sandbox, tier, deadline);
        assert!(matches!(bad.encode(), Err(WireError::InvalidField(_))));
        let mut b = compute_request(JobKind::Sandbox, tier, 0).encode().unwrap();
        b[152..160].copy_from_slice(&deadline.to_le_bytes());
        assert!(matches!(
            JobCreateRequest::decode(&b),
            Err(WireError::InvalidField(_))
        ));
    }

    // Unknown tiers are refused.
    let mut b = bytes;
    b[113] = 3;
    assert_eq!(
        JobCreateRequest::decode(&b),
        Err(WireError::InvalidDiscriminant {
            field: "create_flags.tier",
            value: 3
        })
    );

    // The bytes around the field stay reserved.
    for i in [149usize, 150, 151, 172, 175] {
        let mut b = bytes;
        b[i] = 1;
        assert_eq!(
            JobCreateRequest::decode(&b),
            Err(WireError::NonZeroReserved("create_record.reserved"))
        );
    }
}

#[test]
fn version_1_records_are_refused_for_every_record_kind() {
    assert_eq!(RECORD_VERSION, 2);
    assert_eq!(MIN_SUPPORTED_RECORD_VERSION, 2);
    assert!(!is_supported_record_version(1));

    let mut create = compute_request(JobKind::Sandbox, JobTier::Spot, 0);
    let mut create_bytes = create.encode().unwrap();
    create_bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        JobCreateRequest::decode(&create_bytes),
        Err(WireError::UnsupportedVersion(1))
    );
    create.record_version = 1;
    assert_eq!(create.validate(), Err(WireError::UnsupportedVersion(1)));
    assert_eq!(create.encode(), Err(WireError::UnsupportedVersion(1)));

    let mut placement = PlacementRecord::assigned(
        JobId::new(1, 2),
        10,
        Attempt(1),
        PlacementEpoch(1),
        0,
        0,
        1_800_000_000_000,
    );
    let mut placement_bytes = placement.encode().unwrap();
    placement_bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        PlacementRecord::decode(&placement_bytes),
        Err(WireError::UnsupportedVersion(1))
    );
    placement.record_version = 1;
    assert_eq!(placement.encode(), Err(WireError::UnsupportedVersion(1)));

    let mut exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(1, 2),
        reason: ExitReason::Exited,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_800_000_005_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let mut exit_bytes = exit.encode().unwrap();
    exit_bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        ExitRecord::decode(&exit_bytes),
        Err(WireError::UnsupportedVersion(1))
    );
    exit.record_version = 1;
    assert_eq!(exit.encode(), Err(WireError::UnsupportedVersion(1)));
}

#[test]
fn cron_firing_id_is_one_id_per_schedule_slot() {
    let id = deterministic_cron_firing_id(0x0102_0304_0506_0708, 1_800_000_000);
    // Python: hashlib.sha256(b"rvisor.cron-firing.v1" + struct.pack("<QQ", s, t)).digest()[:16]
    assert_eq!(
        id,
        [
            0x93, 0xb2, 0xc3, 0xd6, 0xb3, 0x3c, 0xbe, 0xe3, 0x95, 0x85, 0x37, 0x4b, 0x7e, 0xdc,
            0x60, 0x98
        ]
    );
    let mut packed = [0u8; 16];
    packed[0..8].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
    packed[8..16].copy_from_slice(&1_800_000_000u64.to_le_bytes());
    assert_ne!(id, packed);
    assert_eq!(
        id,
        deterministic_cron_firing_id(0x0102_0304_0506_0708, 1_800_000_000)
    );
    assert_ne!(
        id,
        deterministic_cron_firing_id(0x0102_0304_0506_0708, 1_800_000_060)
    );
    assert_ne!(
        id,
        deterministic_cron_firing_id(0x0102_0304_0506_0709, 1_800_000_000)
    );
}

#[test]
fn placement_and_exit_records_fixed_64_bytes() {
    assert_eq!(PlacementRecord::WIRE_LEN, 64);
    assert_eq!(ExitRecord::WIRE_LEN, 64);

    let p = PlacementRecord {
        record_version: RECORD_VERSION,
        kind: PlacementKind::MoveIntent,
        job_id: JobId::new(3, 987_654_321),
        worker_id: 55,
        epoch: PlacementEpoch(9),
        network_id: 0xDEAD_BEEF,
        egress_block: 0xCAFE_BABE,
        attempt: Attempt(2),
        placed_at_unix_ms: 1_800_000_001_234,
    };
    let p_bytes = p.encode().unwrap();
    assert_eq!(PlacementRecord::decode(&p_bytes).unwrap(), p);

    let e = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: p.job_id,
        reason: ExitReason::Exited,
        worker_id: p.worker_id,
        epoch: p.epoch,
        attempt: p.attempt,
        exit_code: 0,
        exited_at_unix_ms: 1_800_000_005_000,
        cpu_usec_total: 123_456,
        mem_byte_ms_total: 789_012_345,
    };
    let e_bytes = e.encode().unwrap();
    assert_eq!(ExitRecord::decode(&e_bytes).unwrap(), e);
}

/// Default frames use `PROTOCOL_VERSION` (7); older versions 1..=6 are refused.
#[test]
fn default_frames_use_protocol_version_7_and_refuse_older() {
    assert_eq!(PROTOCOL_VERSION, PROTOCOL_VERSION);
    assert_eq!(PROTOCOL_VERSION, 7);
    assert_eq!(PROTOCOL_VERSION, 7);

    let terminate = WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(2),
        job_id: JobId::new(1, 3),
        epoch: PlacementEpoch(1),
        grace_ms: 4,
    });
    let frame = terminate.encode_frame(7).unwrap();
    assert_eq!(
        frame,
        terminate
            .encode_frame_with_version(PROTOCOL_VERSION, 7)
            .unwrap()
    );
    assert_eq!(FrameHeader::decode(&frame).unwrap().version, 7);

    let ready = RuntimeControlMessage::Ready;
    let frame = ready.encode_frame(7).unwrap();
    assert_eq!(
        frame,
        ready
            .encode_frame_with_version(PROTOCOL_VERSION, 7)
            .unwrap()
    );
    assert_eq!(FrameHeader::decode(&frame).unwrap().version, 7);
}

#[test]
fn spawn_source_bare_has_its_own_wire_tag() {
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [9; 16],
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::Bare {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xDD; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Bare,
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item],
    });
    let frame = batch
        .encode_frame_with_version(PROTOCOL_VERSION, 1)
        .unwrap();
    // Header, two terms, count, request id, job id, attempt, epoch, then the source tag.
    let tag_at = FrameHeader::WIRE_LEN + 8 + 8 + 4 + 16 + 10 + 4 + 8;
    assert_eq!(frame[tag_at], 2);
    assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, batch);
    assert_eq!(batch.encode_frame(1).unwrap(), frame);

    assert_eq!(PROTOCOL_VERSION, PROTOCOL_VERSION);
    for version in 1u16..PROTOCOL_VERSION {
        assert_eq!(
            batch.encode_frame_with_version(version, 1),
            Err(WireError::UnsupportedVersion(version))
        );
        let mut older = frame.clone();
        older[4..6].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            WorkerMessage::decode_frame(&older),
            Err(WireError::UnsupportedVersion(version))
        );
    }
    let mut unknown = frame.clone();
    unknown[tag_at] = 4;
    assert_eq!(
        WorkerMessage::decode_frame(&unknown),
        Err(WireError::InvalidDiscriminant {
            field: "spawn_item.source",
            value: 4
        })
    );
}

#[test]
fn spawn_source_image_build_has_its_own_wire_tag() {
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [10; 16],
        job_id: JobId::new(1, 2),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ImageBuild {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xEE; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 7,
        environment_id: 3,
        mesh_ids: [MESH_ID_BIT | 0x10, 0, 0, 0],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item],
    });
    let frame = batch
        .encode_frame_with_version(PROTOCOL_VERSION, 1)
        .unwrap();
    // Header, two terms, count, request id, job id, attempt, epoch, then the source tag.
    let tag_at = FrameHeader::WIRE_LEN + 8 + 8 + 4 + 16 + 10 + 4 + 8;
    assert_eq!(frame[tag_at], 3);
    assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, batch);

    // Unknown source tag is rejected.
    let mut unknown = frame.clone();
    unknown[tag_at] = 4;
    assert_eq!(
        WorkerMessage::decode_frame(&unknown),
        Err(WireError::InvalidDiscriminant {
            field: "spawn_item.source",
            value: 4,
        })
    );

    // A SpawnBatch cut inside the 33-byte ImageBuild spec fails cleanly with BufferTooShort.
    let payload = &frame[FrameHeader::WIRE_LEN..];
    let spec_start = tag_at - FrameHeader::WIRE_LEN + 1;
    let cut = spec_start + 16;
    assert_eq!(
        WorkerMessage::decode_payload(PROTOCOL_VERSION, 3, &payload[..cut]),
        Err(WireError::BufferTooShort {
            expected: spec_start + BlobId::WIRE_LEN,
            actual: cut,
        })
    );

    // Unsupported header versions are rejected.
    for bad_version in [0u16, PROTOCOL_VERSION + 1] {
        let mut bad_frame = frame.clone();
        bad_frame[4..6].copy_from_slice(&bad_version.to_le_bytes());
        assert_eq!(
            WorkerMessage::decode_frame(&bad_frame),
            Err(WireError::UnsupportedVersion(bad_version))
        );
    }
}

#[test]
fn exit_report_result_wire_layout() {
    let lease_term = LeaseTerm(5);
    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(2, 100),
        reason: ExitReason::Exited,
        worker_id: 77,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_900_000_010_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let expected_payload_len = 8 + ExitRecord::WIRE_LEN + BlobId::WIRE_LEN;

    // Both zero and non-zero results are always on the wire after the 64-byte ExitRecord.
    let non_zero = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x77; 32],
    );
    for (corr, result) in [(42u64, BlobId::ZERO), (43u64, non_zero)] {
        let msg = WorkerMessage::ExitReport(ExitReport {
            lease_term,
            record,
            result,
        });
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, corr)
            .unwrap();
        assert_eq!(frame.len(), FrameHeader::WIRE_LEN + expected_payload_len);
        assert_eq!(&frame[frame.len() - BlobId::WIRE_LEN..], &result.to_bytes());
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.version, PROTOCOL_VERSION);
        assert_eq!(hdr.payload_len as usize, expected_payload_len);
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(decoded, msg);
    }

    let sample = WorkerMessage::ExitReport(ExitReport {
        lease_term,
        record,
        result: non_zero,
    });
    let frame = sample
        .encode_frame_with_version(PROTOCOL_VERSION, 44)
        .unwrap();
    let payload = &frame[FrameHeader::WIRE_LEN..];
    assert_eq!(payload.len(), expected_payload_len);

    // Every truncation of the payload fails with BufferTooShort and never panics.
    for len in 0..payload.len() {
        assert!(
            matches!(
                WorkerMessage::decode_payload(PROTOCOL_VERSION, 12, &payload[..len]),
                Err(WireError::BufferTooShort { .. })
            ),
            "truncated ExitReport payload of {len} bytes must fail with BufferTooShort"
        );
    }

    // One extra trailing byte fails with TrailingBytes(1).
    let mut with_trailing = payload.to_vec();
    with_trailing.push(0xAA);
    assert_eq!(
        WorkerMessage::decode_payload(PROTOCOL_VERSION, 12, &with_trailing),
        Err(WireError::TrailingBytes(1))
    );

    // Unsupported header versions are rejected.
    for bad_version in [0u16, PROTOCOL_VERSION + 1] {
        let mut bad_frame = frame.clone();
        bad_frame[4..6].copy_from_slice(&bad_version.to_le_bytes());
        assert_eq!(
            WorkerMessage::decode_frame(&bad_frame),
            Err(WireError::UnsupportedVersion(bad_version))
        );
    }
}

#[test]
fn spawn_item_tenant_env_and_meshes_are_on_the_wire_from_version_3() {
    let mesh_ids = [
        MESH_ID_BIT | 0x10,
        MESH_ID_BIT | 0x20,
        MESH_ID_BIT | 0x30,
        MESH_ID_BIT | 0x40,
    ];
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [4; 16],
        job_id: JobId::new(1, 2),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 0x0123_4567_89AB_CDEF,
        environment_id: 0x1122_3344,
        mesh_ids,
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let batch = |tenant_id, environment_id, mesh_ids| {
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![SpawnItem {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                tenant_id,
                environment_id,
                mesh_ids,
                ..item.clone()
            }],
        })
    };
    assert_eq!(PROTOCOL_VERSION, PROTOCOL_VERSION);
    let v5 = batch(item.tenant_id, item.environment_id, item.mesh_ids)
        .encode_frame_with_version(PROTOCOL_VERSION, 1)
        .unwrap();
    // 8 bytes tenant_id + 4 bytes environment_id + 32 bytes mesh_ids = 44 bytes before the GPU request + 4-byte sealed_secrets length + 1-byte vivid_cpu_tag length.
    let tail = &v5[v5.len() - 67..v5.len() - 23];
    assert_eq!(&tail[0..8], &item.tenant_id.to_le_bytes());
    assert_eq!(&tail[8..12], &item.environment_id.to_le_bytes());
    for (i, m) in mesh_ids.iter().enumerate() {
        assert_eq!(&tail[12 + i * 8..20 + i * 8], &m.to_le_bytes());
    }
    assert_eq!(
        WorkerMessage::decode_frame(&v5).unwrap().1,
        batch(item.tenant_id, item.environment_id, item.mesh_ids)
    );
    // Versions below 5 are refused on both encode and decode.
    for old_ver in 1u16..PROTOCOL_VERSION {
        assert_eq!(
            batch(item.tenant_id, item.environment_id, item.mesh_ids)
                .encode_frame_with_version(old_ver, 1),
            Err(WireError::UnsupportedVersion(old_ver))
        );
        let mut old_frame = v5.clone();
        old_frame[4..6].copy_from_slice(&old_ver.to_le_bytes());
        assert_eq!(
            WorkerMessage::decode_frame(&old_frame),
            Err(WireError::UnsupportedVersion(old_ver))
        );
    }

    // Non-canonical mesh_ids in SpawnItem are refused on both encode and decode.
    let bad_forms = [
        [1, 0, 0, 0],
        [0, MESH_ID_BIT | 1, 0, 0],
        [MESH_ID_BIT | 2, MESH_ID_BIT | 1, 0, 0],
        [MESH_ID_BIT | 1, MESH_ID_BIT | 1, 0, 0],
        [MESH_ID_BIT | 1, 0, MESH_ID_BIT | 2, 0],
    ];
    for bad_meshes in bad_forms {
        let bad_batch = batch(item.tenant_id, item.environment_id, bad_meshes);
        assert!(matches!(
            bad_batch.encode_frame_with_version(PROTOCOL_VERSION, 1),
            Err(WireError::InvalidField(_))
        ));
        let mut mutated = v5.clone();
        let mesh_start = mutated.len() - 55;
        for (i, m) in bad_meshes.iter().enumerate() {
            mutated[mesh_start + i * 8..mesh_start + (i + 1) * 8].copy_from_slice(&m.to_le_bytes());
        }
        assert!(matches!(
            WorkerMessage::decode_frame(&mutated),
            Err(WireError::InvalidField(_))
        ));
    }
}

#[test]
fn worker_and_warden_messages_roundtrip() {
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let job_id = JobId::new(2, 100);

    let messages = vec![
        WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: "worker-a".into(),
            listen_addr: "127.0.0.1:41234".into(),
            tunnel_addr: "10.0.0.7:45000".into(),
            probe: HostProbe {
                arch: HostArch::Arm64,
                cpu_feature_fingerprint: [0x33; 32],
                total_memory_mib: 16384,
                total_cpu_millis: 8000,
                has_kvm: false,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable: true,
                reclaim_notice_ms: 120_000,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 12,
                page_size_bytes: 4096,
                user_va_bits: 48,
                warden_build_digest: [0x44; 32],
                gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
                gpu_classes: Vec::new(),
                vivid_machine_view_digest: [0; 32],
                vivid_cpu_tags: Vec::new(),
            },
        }),
        WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 77,
            lease_term: LeaseTerm(5),
            lease_duration_ms: 15_000,
            fence_margin_ms: 3_000,
            tunnel_key: [0x55; 32],
            telemetry_interval_ms: 500,
        }),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![
                SpawnItem {
                    gpu_count: 0,
                    gpu_kind: rvisor_protocol::GpuKind::ANY,
                    request_id: [1; 16],
                    job_id,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    source: SpawnSource::ColdBoot {
                        spec: BlobId::new(idx_tag, [0xAA; 32]),
                    },
                    mode: SpawnMode::Clone,
                    runtime: JobRuntime::Warden,
                    limits: JobLimits {
                        cpu_millis: 1000,
                        memory_mib: 256,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 0x0123_4567_89AB_CDEF,
                    environment_id: 5,
                    mesh_ids: [MESH_ID_BIT | 1, MESH_ID_BIT | 2, 0, 0],
                    sealed_secrets: Vec::new(),
                    vivid_cpu_tag: None,
                },
                SpawnItem {
                    gpu_count: 0,
                    gpu_kind: rvisor_protocol::GpuKind::ANY,
                    request_id: [2; 16],
                    job_id: JobId::new(2, 101),
                    attempt: Attempt(2),
                    epoch: PlacementEpoch(4),
                    source: SpawnSource::Manifest {
                        manifest: BlobId::new(idx_tag, [0xCC; 32]),
                        spec: BlobId::ZERO,
                    },
                    mode: SpawnMode::Resume,
                    runtime: JobRuntime::Warden,
                    limits: JobLimits {
                        cpu_millis: 2000,
                        memory_mib: 1024,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 0,
                    environment_id: 0,
                    mesh_ids: [0; 4],
                    sealed_secrets: Vec::new(),
                    vivid_cpu_tag: None,
                },
                SpawnItem {
                    gpu_count: 0,
                    gpu_kind: rvisor_protocol::GpuKind::ANY,
                    request_id: [3; 16],
                    job_id: JobId::new(2, 102),
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    source: SpawnSource::Bare {
                        spec: BlobId::new(idx_tag, [0xDD; 32]),
                    },
                    mode: SpawnMode::Clone,
                    runtime: JobRuntime::Bare,
                    limits: JobLimits {
                        cpu_millis: 500,
                        memory_mib: 128,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 9,
                    environment_id: 0,
                    mesh_ids: [0; 4],
                    sealed_secrets: Vec::new(),
                    vivid_cpu_tag: None,
                },
                SpawnItem {
                    gpu_count: 0,
                    gpu_kind: rvisor_protocol::GpuKind::ANY,
                    request_id: [4; 16],
                    job_id: JobId::new(2, 103),
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    source: SpawnSource::ImageBuild {
                        spec: BlobId::new(idx_tag, [0xEE; 32]),
                    },
                    mode: SpawnMode::Clone,
                    runtime: JobRuntime::Warden,
                    limits: JobLimits {
                        cpu_millis: 500,
                        memory_mib: 128,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 9,
                    environment_id: 0,
                    mesh_ids: [0; 4],
                    sealed_secrets: Vec::new(),
                    vivid_cpu_tag: None,
                },
            ],
        }),
        WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: [1; 16],
            job_id,
            attempt: Attempt(1),
            decision: AdmitDecision::Admitted,
        }),
        WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: [2; 16],
            job_id: JobId::new(2, 101),
            attempt: Attempt(2),
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        }),
        WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: [1; 16],
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            outcome: ReadyOutcome::Ready {
                control_endpoint: "/tmp/s.sock".into(),
            },
        }),
        WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: [2; 16],
            job_id: JobId::new(2, 101),
            attempt: Attempt(2),
            epoch: PlacementEpoch(4),
            outcome: ReadyOutcome::Failed {
                code: -2,
                message: "missing blob".into(),
            },
        }),
        WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: [1; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 1_900_000_000_000,
        }),
        WorkerMessage::CancelResponse(CancelResponse {
            request_id: [1; 16],
            attempt: Attempt(1),
            status: CancelStatus::Cancelled,
        }),
        WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 5000,
        }),
        WorkerMessage::TerminateResponse(TerminateResponse {
            job_id,
            status: TerminateStatus::Delivered,
        }),
        WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(5),
            deadline_ms: 90_000,
        }),
        WorkerMessage::DrainResponse(DrainResponse {
            worker_id: 77,
            active_jobs: 3,
            pending_exits: 1,
            accepted: true,
        }),
        WorkerMessage::ExitReport(ExitReport {
            lease_term: LeaseTerm(5),
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_900_000_010_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        WorkerMessage::ExitReport(ExitReport {
            lease_term: LeaseTerm(5),
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: JobId::new(2, 103),
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_900_000_020_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::new(idx_tag, [0xFE; 32]),
        }),
        WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
    ];

    for (i, msg) in messages.iter().enumerate() {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, i as u64)
            .unwrap();
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.version, PROTOCOL_VERSION);
        assert_eq!(hdr.correlation_id, i as u64);
        assert_eq!(&decoded, msg);
        let decoded_payload = WorkerMessage::decode_payload(
            hdr.version,
            hdr.msg_type,
            &frame[FrameHeader::WIRE_LEN..],
        )
        .unwrap();
        assert_eq!(&decoded_payload, msg);
    }

    let warden_msgs = [
        RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
        RuntimeControlMessage::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION,
        },
        RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id,
            worker_id: 77,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: BlobId::new(idx_tag, [0xAA; 32]),
            lease_deadline_ms: 12_000,
        }),
        RuntimeControlMessage::Ready,
        RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 5_000 }),
        RuntimeControlMessage::QueryStatus,
        RuntimeControlMessage::Status(RuntimeStatus::Running),
        RuntimeControlMessage::Exited(ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id: 77,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1_900_000_010_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }),
        RuntimeControlMessage::Error {
            code: -1,
            message: "failed".into(),
        },
    ];
    for (i, msg) in warden_msgs.iter().enumerate() {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, 100 + i as u64)
            .unwrap();
        let (hdr, decoded) = RuntimeControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, 100 + i as u64);
        assert_eq!(&decoded, msg);
        let decoded_payload = RuntimeControlMessage::decode_payload(
            hdr.version,
            hdr.msg_type,
            &frame[FrameHeader::WIRE_LEN..],
        )
        .unwrap();
        assert_eq!(&decoded_payload, msg);
    }
}

#[test]
fn versioning_negotiation_frame_cap_and_blob_tag_validation() {
    assert!(is_supported_record_version(RECORD_VERSION));
    assert!(is_supported_record_version(MIN_SUPPORTED_RECORD_VERSION));
    assert!(!is_supported_record_version(0));
    assert!(!is_supported_record_version(RECORD_VERSION + 1));

    assert_eq!(
        negotiate_protocol_version(PROTOCOL_VERSION, PROTOCOL_VERSION),
        Some(PROTOCOL_VERSION)
    );
    assert_eq!(
        negotiate_protocol_version(0, PROTOCOL_VERSION + 5),
        Some(PROTOCOL_VERSION)
    );
    assert_eq!(
        negotiate_protocol_version(PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 2),
        None
    );
    assert_eq!(negotiate_protocol_version(3, 1), None);

    // Oversized frame header is rejected before payload allocation.
    let bad_hdr = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 1,
        payload_len: MAX_FRAME_PAYLOAD_LEN + 1,
        correlation_id: 9,
    };
    assert_eq!(
        FrameHeader::decode(&bad_hdr.encode()),
        Err(WireError::FrameTooLarge {
            len: MAX_FRAME_PAYLOAD_LEN + 1,
            max: MAX_FRAME_PAYLOAD_LEN,
        })
    );

    // Unsupported wire version rejected by encode_frame_with_version and decode_payload.
    assert_eq!(
        RuntimeControlMessage::Ready.encode_frame_with_version(PROTOCOL_VERSION + 1, 1),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );
    assert_eq!(
        WorkerMessage::decode_payload(PROTOCOL_VERSION + 1, 2, &[]),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );
    assert_eq!(
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION + 1, 102, &[]),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );

    // Data-class blob tag rejected on JobCreateRequest with non-zero digests.
    let bad_tag_req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 0,
        tenant_id: 1,
        request_id: [1; 16],
        manifest_digest: [0; 32],
        spec_digest: [0xAA; 32],
        cpu_millis: 500,
        memory_mib: 128,
        deadline_unix_ms: 1000,
        flags: CreateFlags::default(),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    assert!(matches!(
        bad_tag_req.encode(),
        Err(WireError::InvalidField(_))
    ));
}

#[test]
fn protocol_v7_messages_round_trip_and_older_versions_are_refused() {
    use rvisor_protocol::{
        LeaseRenewRequest, LeaseRenewResponse, ShardWatermark, SnapshotRequest, SnapshotResponse,
        SnapshotStatus, TelemetryBatch,
    };

    assert_eq!(PROTOCOL_VERSION, 7);
    assert_eq!(PROTOCOL_VERSION, 7);
    assert_eq!(negotiate_protocol_version(1, 7), Some(7));
    assert_eq!(negotiate_protocol_version(7, 7), Some(7));
    assert_eq!(negotiate_protocol_version(1, 6), None);
    assert_eq!(negotiate_protocol_version(5, 5), None);
    assert_eq!(negotiate_protocol_version(1, 4), None);
    assert_eq!(negotiate_protocol_version(1, 1), None);
    assert_eq!(negotiate_protocol_version(1, 2), None);
    assert_eq!(negotiate_protocol_version(2, 3), None);
    assert_eq!(negotiate_protocol_version(4, 4), None);

    let current_worker_msgs = [
        WorkerMessage::TelemetryBatch(TelemetryBatch {
            worker_id: 42,
            lease_term: LeaseTerm(7),
            region_id: 1,
            az_id: 3,
            vpc_id: 900,
            free_cpu_millis: 12_000,
            free_memory_mib: 32_768,
            active_jobs: 19,
            pending_exits: 2,
            draining: true,
            drain_deadline_ms: 120_000,
            reclaim_notice_received: true,
            reclaim_deadline_ms: 95_000,
            exposure_bytes: 256 * 1024 * 1024,
            drain_rate_bps: 1024 * 1024 * 1024,
            watermarks: vec![
                ShardWatermark {
                    shard_id: 0,
                    last_applied_sequence: 1001,
                },
                ShardWatermark {
                    shard_id: 7,
                    last_applied_sequence: 55_432,
                },
            ],
            job_activity: vec![
                rvisor_protocol::JobActivitySample {
                    job_id: JobId::new(0, 1001),
                    last_active_ms: 1_900_000_005_000,
                },
                rvisor_protocol::JobActivitySample {
                    job_id: JobId::new(7, 55_432),
                    last_active_ms: 1_900_000_009_123,
                },
            ],
        }),
        WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id: 42,
            current_lease_term: LeaseTerm(7),
            draining: false,
            drain_until_ms: 0,
        }),
        WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 42,
            lease_term: LeaseTerm(8),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            accepted: true,
        }),
        WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(11),
            lease_term: LeaseTerm(8),
            job_id: JobId::new(2, 99),
            epoch: PlacementEpoch(4),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(2, 99),
            epoch: PlacementEpoch(4),
            status: SnapshotStatus::Committed,
            captured_parts: SnapshotParts::FS_AND_MEMORY,
            manifest: BlobId::new(BlobTag::default(), [0x5A; 32]),
            dirty_bytes: 16 * 1024 * 1024,
            message: String::new(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        }),
        WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(2, 99),
            epoch: PlacementEpoch(4),
            status: SnapshotStatus::StaleTerm,
            captured_parts: SnapshotParts::NONE,
            manifest: BlobId::default(),
            dirty_bytes: 0,
            message: "stale lease".into(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        }),
    ];

    for (i, msg) in current_worker_msgs.iter().enumerate() {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, 500 + i as u64)
            .expect("encode worker message");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode worker message");
        assert_eq!(hdr.version, PROTOCOL_VERSION);
        assert_eq!(hdr.correlation_id, 500 + i as u64);
        assert_eq!(&decoded, msg);

        for old_ver in 1u16..PROTOCOL_VERSION {
            assert_eq!(
                msg.encode_frame_with_version(old_ver, 500 + i as u64),
                Err(WireError::UnsupportedVersion(old_ver))
            );
            assert_eq!(
                WorkerMessage::decode_payload(
                    old_ver,
                    hdr.msg_type,
                    &frame[FrameHeader::WIRE_LEN..]
                ),
                Err(WireError::UnsupportedVersion(old_ver))
            );
        }
    }

    let manifest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x6D; 32],
    );
    for (i, msg) in [
        RuntimeControlMessage::RenewLease {
            lease_deadline_ms: 45_000,
        },
        RuntimeControlMessage::RenewLeaseAck,
        RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id: JobId::new(4, 9),
            worker_id: 77,
            attempt: Attempt(2),
            epoch: PlacementEpoch(5),
            manifest,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Clone,
            lease_deadline_ms: 12_000,
        }),
        RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(5),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        RuntimeControlMessage::SnapshotCommitted(RuntimeSnapshotCommitted {
            manifest,
            captured_parts: SnapshotParts::FS_AND_MEMORY,
            bytes_written: 1 << 20,
        }),
    ]
    .iter()
    .enumerate()
    {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, 900 + i as u64)
            .expect("encode warden message");
        let (hdr, decoded) =
            RuntimeControlMessage::decode_frame(&frame).expect("decode warden message");
        assert_eq!(hdr.version, PROTOCOL_VERSION);
        assert_eq!(&decoded, msg);
        for old_ver in 1u16..PROTOCOL_VERSION {
            assert_eq!(
                msg.encode_frame_with_version(old_ver, 900 + i as u64),
                Err(WireError::UnsupportedVersion(old_ver))
            );
            assert_eq!(
                RuntimeControlMessage::decode_payload(
                    old_ver,
                    hdr.msg_type,
                    &frame[FrameHeader::WIRE_LEN..],
                ),
                Err(WireError::UnsupportedVersion(old_ver))
            );
        }
    }

    assert_eq!(
        RuntimeControlMessage::SnapshotCommitted(RuntimeSnapshotCommitted {
            manifest,
            captured_parts: SnapshotParts::NONE,
            bytes_written: 0,
        })
        .encode_frame(1),
        Err(WireError::InvalidField(
            "warden_snapshot_committed.captured_parts"
        ))
    );
    let start = RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
        job_id: JobId::new(4, 9),
        worker_id: 77,
        attempt: Attempt(2),
        epoch: PlacementEpoch(5),
        manifest,
        spec_blob: BlobId::ZERO,
        mode: SpawnMode::Resume,
        lease_deadline_ms: 12_000,
    })
    .encode_frame(3)
    .unwrap();
    let mut bad_mode = start.clone();
    bad_mode[FrameHeader::WIRE_LEN + 10 + 8 + 4 + 8 + 33 + 33] = 7;
    assert_eq!(
        RuntimeControlMessage::decode_frame(&bad_mode),
        Err(WireError::InvalidDiscriminant {
            field: "warden_start_from_manifest.mode",
            value: 7,
        })
    );

    // Older versions (1..=4) are refused even for simple messages like Ready.
    for old_ver in 1u16..PROTOCOL_VERSION {
        assert_eq!(
            RuntimeControlMessage::Ready.encode_frame_with_version(old_ver, 77),
            Err(WireError::UnsupportedVersion(old_ver))
        );
    }
}

#[test]
fn snapshot_parts_validation_enforced_on_encode_and_decode() {
    use rvisor_protocol::{SnapshotRequest, SnapshotResponse, SnapshotStatus};

    assert_eq!(SnapshotParts::FILESYSTEM.0, 0x01);
    assert_eq!(SnapshotParts::MEMORY.0, 0x02);
    assert_eq!(SnapshotParts::GPU.0, 0x04);
    assert_eq!(SnapshotParts::FS_AND_MEMORY.0, 0x03);
    assert_eq!(SnapshotParts::FULL_GPU.0, 0x07);
    assert!(SnapshotParts::FILESYSTEM.is_image_only());
    assert!(!SnapshotParts::FS_AND_MEMORY.is_image_only());
    assert_eq!(
        SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        SnapshotParts::FS_AND_MEMORY
    );
    assert_eq!(
        SnapshotParts::FS_AND_MEMORY.validate(),
        Ok(SnapshotParts::FS_AND_MEMORY)
    );
    assert_eq!(
        SnapshotParts(0x05).validate(),
        Err(WireError::InvalidField("snapshot_parts"))
    );
    assert_eq!(
        SnapshotParts(0x08).validate(),
        Err(WireError::NonZeroReserved("snapshot_parts"))
    );

    // Every valid requested/committed combination round-trips cleanly.
    for valid_parts in [
        SnapshotParts::FILESYSTEM,
        SnapshotParts::FS_AND_MEMORY,
        SnapshotParts::FULL_GPU,
    ] {
        let req = WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            mode: SnapshotMode::Fork,
            parts: valid_parts,
        });
        let req_frame = req
            .encode_frame_with_version(PROTOCOL_VERSION, 100)
            .expect("encode valid SnapshotRequest");
        let (_, decoded_req) =
            WorkerMessage::decode_frame(&req_frame).expect("decode valid SnapshotRequest");
        assert_eq!(decoded_req, req);

        let resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            status: SnapshotStatus::Committed,
            captured_parts: valid_parts,
            manifest: BlobId::new(BlobTag::default(), [0xAB; 32]),
            dirty_bytes: 4096,
            message: String::new(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        });
        let resp_frame = resp
            .encode_frame_with_version(PROTOCOL_VERSION, 101)
            .expect("encode valid SnapshotResponse");
        let (_, decoded_resp) =
            WorkerMessage::decode_frame(&resp_frame).expect("decode valid SnapshotResponse");
        assert_eq!(decoded_resp, resp);
    }

    // Obtain a valid wire frame for SnapshotRequest and SnapshotResponse so we can mutate
    // the exact wire byte and verify decode rejects every invalid combination too.
    let mut base_req_frame = WorkerMessage::SnapshotRequest(SnapshotRequest {
        leader_term: LeaderTerm(3),
        lease_term: LeaseTerm(5),
        job_id: JobId::new(1, 7),
        epoch: PlacementEpoch(2),
        mode: SnapshotMode::Stop,
        parts: SnapshotParts::FS_AND_MEMORY,
    })
    .encode_frame_with_version(PROTOCOL_VERSION, 200)
    .expect("encode base request");
    let req_parts_idx = base_req_frame.len() - 1;
    assert_eq!(
        base_req_frame[req_parts_idx],
        SnapshotParts::FS_AND_MEMORY.0
    );

    let mut base_resp_frame = WorkerMessage::SnapshotResponse(SnapshotResponse {
        job_id: JobId::new(1, 7),
        epoch: PlacementEpoch(2),
        status: SnapshotStatus::Committed,
        captured_parts: SnapshotParts::FS_AND_MEMORY,
        manifest: BlobId::new(BlobTag::default(), [0xCD; 32]),
        dirty_bytes: 0,
        message: String::new(),
        vivid_cpu_tag: None,
        vivid_machine_view_digest: [0; 32],
    })
    .encode_frame_with_version(PROTOCOL_VERSION, 201)
    .expect("encode base response");
    // Layout after FrameHeader: job_id(10) + epoch(8) + status(1) + captured_parts(1)
    let resp_parts_idx = FrameHeader::WIRE_LEN + 10 + 8 + 1;
    assert_eq!(
        base_resp_frame[resp_parts_idx],
        SnapshotParts::FS_AND_MEMORY.0
    );

    // Invalid part combinations rejected on BOTH encode and decode.
    let invalid_cases = [
        (
            0x00u8,
            WireError::InvalidField("snapshot_request.parts"),
            WireError::InvalidField("snapshot_response.captured_parts"),
        ),
        (
            0x02u8,
            WireError::InvalidField("snapshot_request.parts"),
            WireError::InvalidField("snapshot_response.captured_parts"),
        ),
        (
            0x04u8,
            WireError::InvalidField("snapshot_request.parts"),
            WireError::InvalidField("snapshot_response.captured_parts"),
        ),
        // GPU without MEMORY must be refused.
        (
            0x05u8,
            WireError::InvalidField("snapshot_request.parts"),
            WireError::InvalidField("snapshot_response.captured_parts"),
        ),
        (
            0x06u8,
            WireError::InvalidField("snapshot_request.parts"),
            WireError::InvalidField("snapshot_response.captured_parts"),
        ),
        // Reserved upper bits must be refused.
        (
            0x08u8,
            WireError::NonZeroReserved("snapshot_request.parts"),
            WireError::NonZeroReserved("snapshot_response.captured_parts"),
        ),
        (
            0x83u8,
            WireError::NonZeroReserved("snapshot_request.parts"),
            WireError::NonZeroReserved("snapshot_response.captured_parts"),
        ),
        (
            0xFFu8,
            WireError::NonZeroReserved("snapshot_request.parts"),
            WireError::NonZeroReserved("snapshot_response.captured_parts"),
        ),
    ];

    for (raw, req_err, resp_err) in invalid_cases {
        let bad_req = WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts(raw),
        });
        assert_eq!(
            bad_req.encode_frame_with_version(PROTOCOL_VERSION, 202),
            Err(req_err.clone())
        );
        base_req_frame[req_parts_idx] = raw;
        assert_eq!(WorkerMessage::decode_frame(&base_req_frame), Err(req_err));

        let bad_resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            status: SnapshotStatus::Committed,
            captured_parts: SnapshotParts(raw),
            manifest: BlobId::default(),
            dirty_bytes: 0,
            message: String::new(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        });
        assert_eq!(
            bad_resp.encode_frame_with_version(PROTOCOL_VERSION, 203),
            Err(resp_err.clone())
        );
        base_resp_frame[resp_parts_idx] = raw;
        assert_eq!(WorkerMessage::decode_frame(&base_resp_frame), Err(resp_err));
    }

    // Non-committed responses must carry SnapshotParts::NONE (and reject non-empty or reserved bits).
    for status in [
        SnapshotStatus::NotFound,
        SnapshotStatus::AlreadyExited,
        SnapshotStatus::StaleTerm,
        SnapshotStatus::Failed,
    ] {
        let ok_resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            status,
            captured_parts: SnapshotParts::NONE,
            manifest: BlobId::default(),
            dirty_bytes: 0,
            message: "not committed".into(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        });
        let mut frame = ok_resp
            .encode_frame_with_version(PROTOCOL_VERSION, 300)
            .expect("encode non-committed response with NONE");
        let (_, decoded) = WorkerMessage::decode_frame(&frame).expect("decode non-committed");
        assert_eq!(decoded, ok_resp);

        let bad_non_empty = WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            status,
            captured_parts: SnapshotParts::FILESYSTEM,
            manifest: BlobId::default(),
            dirty_bytes: 0,
            message: String::new(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        });
        assert_eq!(
            bad_non_empty.encode_frame_with_version(PROTOCOL_VERSION, 301),
            Err(WireError::InvalidField("snapshot_response.captured_parts"))
        );
        frame[resp_parts_idx] = SnapshotParts::FILESYSTEM.0;
        assert_eq!(
            WorkerMessage::decode_frame(&frame),
            Err(WireError::InvalidField("snapshot_response.captured_parts"))
        );
        let bad_reserved = WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(2),
            status,
            captured_parts: SnapshotParts(0x10),
            manifest: BlobId::default(),
            dirty_bytes: 0,
            message: String::new(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        });
        assert_eq!(
            bad_reserved.encode_frame_with_version(PROTOCOL_VERSION, 302),
            Err(WireError::NonZeroReserved(
                "snapshot_response.captured_parts"
            ))
        );
        frame[resp_parts_idx] = 0x10;
        assert_eq!(
            WorkerMessage::decode_frame(&frame),
            Err(WireError::NonZeroReserved(
                "snapshot_response.captured_parts"
            ))
        );
    }
}

#[test]
fn console_messages_and_frames_roundtrip() {
    use rvisor_protocol::console::{
        CONSOLE_EXIT, CONSOLE_FRAME_HEADER_LEN, CONSOLE_MAX_PAYLOAD, CONSOLE_OUTPUT,
        console_exit_payload, console_frame_header, parse_console_exit, parse_console_frame_header,
        put_console_frame,
    };
    use rvisor_protocol::{
        ConsoleAttachRequest, ConsoleAttachResponse, ConsoleReadRequest, ConsoleReadResponse,
        ConsoleStatus,
    };

    let job_id = JobId::new(3, 77);
    let messages = [
        WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(9),
            job_id,
            epoch: PlacementEpoch(2),
            offset: u64::MAX - 1,
            auth: [0xA5; 32],
        }),
        WorkerMessage::ConsoleAttachResponse(ConsoleAttachResponse {
            job_id,
            status: ConsoleStatus::NoConsole,
        }),
        WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(9),
            job_id,
            epoch: PlacementEpoch(2),
            offset: 5,
            max_len: 1 << 20,
            auth: [7; 32],
        }),
        WorkerMessage::ConsoleReadResponse(ConsoleReadResponse {
            job_id,
            status: ConsoleStatus::Ok,
            offset: 5,
            data: vec![0, 1, 2, 255],
        }),
        WorkerMessage::ConsoleReadResponse(ConsoleReadResponse {
            job_id,
            status: ConsoleStatus::NotFound,
            offset: 0,
            data: Vec::new(),
        }),
    ];
    for (i, msg) in messages.iter().enumerate() {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, i as u64)
            .unwrap();
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, i as u64);
        assert_eq!(&decoded, msg);
    }
    let tags: Vec<u16> = messages[..4]
        .iter()
        .map(|m| {
            FrameHeader::decode(&m.encode_frame_with_version(PROTOCOL_VERSION, 0).unwrap())
                .unwrap()
                .msg_type
        })
        .collect();
    assert_eq!(tags, [19, 20, 21, 22]);

    for (i, msg) in messages.iter().enumerate() {
        for old_ver in 1u16..PROTOCOL_VERSION {
            assert_eq!(
                msg.encode_frame_with_version(old_ver, i as u64),
                Err(WireError::UnsupportedVersion(old_ver)),
                "console messages refused below v5"
            );
        }
    }
    let mut old = messages[0]
        .encode_frame_with_version(PROTOCOL_VERSION, 0)
        .unwrap();
    old[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(
        WorkerMessage::decode_frame(&old),
        Err(WireError::UnsupportedVersion(2))
    );

    let mut bad = messages[1]
        .encode_frame_with_version(PROTOCOL_VERSION, 0)
        .unwrap();
    *bad.last_mut().unwrap() = 9;
    assert_eq!(
        WorkerMessage::decode_frame(&bad),
        Err(WireError::InvalidDiscriminant {
            field: "console.status",
            value: 9
        })
    );

    let mut out = Vec::new();
    put_console_frame(&mut out, CONSOLE_OUTPUT, b"hi");
    assert_eq!(out, [17, 2, 0, 0, 0, b'h', b'i']);
    let header: [u8; CONSOLE_FRAME_HEADER_LEN] = out[..5].try_into().unwrap();
    assert_eq!(parse_console_frame_header(&header), Ok((CONSOLE_OUTPUT, 2)));
    assert_eq!(
        parse_console_frame_header(&console_frame_header(200, CONSOLE_MAX_PAYLOAD)),
        Ok((200, CONSOLE_MAX_PAYLOAD))
    );
    let mut over = console_frame_header(CONSOLE_OUTPUT, 0);
    over[1..].copy_from_slice(&(CONSOLE_MAX_PAYLOAD as u32 + 1).to_le_bytes());
    assert!(matches!(
        parse_console_frame_header(&over),
        Err(WireError::FrameTooLarge { .. })
    ));

    let exit = console_exit_payload(ExitReason::Killed, -9);
    assert_eq!(exit, [3, 0xF7, 0xFF, 0xFF, 0xFF]);
    assert_eq!(parse_console_exit(&exit), Ok((ExitReason::Killed, -9)));
    assert!(parse_console_exit(&exit[..4]).is_err());
    assert!(parse_console_exit(&[5, 0, 0, 0, 0]).is_err());
    assert_eq!(CONSOLE_EXIT, 18);
}

#[test]
fn peer_auth_input_and_mac_test_vector() {
    use rvisor_protocol::peer_auth::{PEER_AUTH_DOMAIN, parse_peer_key};
    use rvisor_protocol::{ConsoleAttachRequest, ConsoleReadRequest};

    let mut attach = WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
        leader_term: LeaderTerm(4),
        lease_term: LeaseTerm(9),
        job_id: JobId::new(3, 77),
        epoch: PlacementEpoch(2),
        offset: 5,
        auth: [0xEE; 32],
    });
    let input = attach.peer_auth_input().unwrap();
    assert_eq!(
        hex(&input),
        "727669736f722e706565722e763113000400000000000000090000000000000003004d000000000000000200\
         00000000000005000000000000000000000000000000000000000000000000000000000000000000000000000000"
    );
    assert!(input.starts_with(PEER_AUTH_DOMAIN));
    let key = parse_peer_key("  test-peer-key\n").unwrap();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key), &input);
    assert_eq!(
        hex(tag.as_ref()),
        "252315a408f7d246dcf0ae6d779b1784dcc45fe1025b40009ab2c921e7b96eb9"
    );
    assert!(attach.set_peer_auth(tag.as_ref().try_into().unwrap()));
    assert_eq!(
        attach.peer_auth_input().unwrap(),
        input,
        "auth is not covered"
    );
    let frame = attach
        .encode_frame_with_version(PROTOCOL_VERSION, 1)
        .unwrap();
    assert_eq!(&frame[frame.len() - 32..], tag.as_ref());

    let mut other_job = attach.clone();
    if let WorkerMessage::ConsoleAttachRequest(m) = &mut other_job {
        m.job_id = JobId::new(3, 78);
    }
    assert_ne!(other_job.peer_auth_input(), Some(input.clone()));
    let read = WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
        leader_term: LeaderTerm(4),
        lease_term: LeaseTerm(9),
        job_id: JobId::new(3, 77),
        epoch: PlacementEpoch(2),
        offset: 5,
        max_len: 0,
        auth: [0; 32],
    });
    assert_ne!(read.peer_auth_input().unwrap()[..16], input[..16]);
    assert!(
        WorkerMessage::DrainRequest(rvisor_protocol::DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 1,
        })
        .peer_auth_input()
        .is_none()
    );

    assert_eq!(parse_peer_key(""), None);
    assert_eq!(parse_peer_key("two words"), None);
    assert_eq!(parse_peer_key("a\tb"), None);
}

#[test]
fn warden_console_resize_roundtrip_and_version_gating() {
    let msg = RuntimeControlMessage::ConsoleResize {
        rows: 42,
        cols: 132,
    };

    // Round-trips cleanly at PROTOCOL_VERSION (v3) with exact 4-byte LE payload.
    let frame = msg
        .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 777)
        .expect("encode ConsoleResize at v3");
    let (hdr, decoded) = RuntimeControlMessage::decode_frame(&frame).expect("decode ConsoleResize");
    assert_eq!(hdr.version, rvisor_protocol::PROTOCOL_VERSION);
    assert_eq!(hdr.msg_type, 114);
    assert_eq!(hdr.payload_len, 4);
    assert_eq!(hdr.correlation_id, 777);
    assert_eq!(decoded, msg);
    assert_eq!(
        &frame[FrameHeader::WIRE_LEN..],
        &[42u16.to_le_bytes(), 132u16.to_le_bytes()].concat()
    );

    // Rejected on encode and decode at versions 1..=4.
    for old in 1u16..PROTOCOL_VERSION {
        assert_eq!(
            msg.encode_frame_with_version(old, 1),
            Err(WireError::UnsupportedVersion(old))
        );
        assert_eq!(
            RuntimeControlMessage::decode_payload(old, 114, &frame[FrameHeader::WIRE_LEN..]),
            Err(WireError::UnsupportedVersion(old))
        );
    }
    assert_eq!(msg.encode_frame(777).unwrap(), frame);

    // Truncated and oversized payloads are rejected.
    assert_eq!(
        RuntimeControlMessage::decode_payload(rvisor_protocol::PROTOCOL_VERSION, 114, &[24, 0]),
        Err(WireError::BufferTooShort {
            expected: 4,
            actual: 2,
        })
    );
    assert_eq!(
        RuntimeControlMessage::decode_payload(
            rvisor_protocol::PROTOCOL_VERSION,
            114,
            &[24, 0, 80, 0, 99]
        ),
        Err(WireError::TrailingBytes(1))
    );
}

#[test]
fn vivid_agent_messages_roundtrip_and_refuse_fields_out_of_bounds() {
    let info = |len: usize| RuntimeControlMessage::AgentInfo {
        agent_version: "0.1.0".to_owned(),
        guest_os: "g".repeat(len),
        guest_arch: "x86_64".to_owned(),
    };
    let samples = [
        (118, info(MAX_AGENT_INFO_STRING_LEN)),
        (
            119,
            RuntimeControlMessage::Quiesce {
                operation_id: 1,
                timeout_ms: 1,
            },
        ),
        (
            119,
            RuntimeControlMessage::Quiesce {
                operation_id: u64::MAX,
                timeout_ms: MAX_QUIESCE_TIMEOUT_MS,
            },
        ),
        (120, RuntimeControlMessage::Quiesced),
        (
            121,
            RuntimeControlMessage::Lifecycle {
                event: LifecycleEvent::Resumed,
                operation_id: 0x0102_0304_0506_0708,
                wall_time_unix_ns: 1_700_000_000_123_456_789,
            },
        ),
        (
            121,
            RuntimeControlMessage::Lifecycle {
                event: LifecycleEvent::Cloned,
                operation_id: u64::MAX,
                wall_time_unix_ns: u64::MAX,
            },
        ),
        (
            121,
            RuntimeControlMessage::Lifecycle {
                event: LifecycleEvent::Continued,
                operation_id: 1,
                wall_time_unix_ns: 0,
            },
        ),
        (122, RuntimeControlMessage::LifecycleAck),
    ];
    for (msg_type, msg) in &samples {
        let frame = msg.encode_frame(41).unwrap();
        let (hdr, decoded) = RuntimeControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(
            (hdr.version, hdr.msg_type, hdr.correlation_id),
            (PROTOCOL_VERSION, *msg_type, 41)
        );
        assert_eq!(&decoded, msg);
        // One byte more than the message has is refused, not ignored.
        let mut payload = frame[FrameHeader::WIRE_LEN..].to_vec();
        payload.push(0);
        assert_eq!(
            RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, *msg_type, &payload),
            Err(WireError::TrailingBytes(1))
        );
    }

    // A string over the bound is refused by the writer, and by the reader whoever wrote it.
    assert_eq!(
        info(MAX_AGENT_INFO_STRING_LEN + 1).encode_frame(0),
        Err(WireError::InvalidField("agent_info.guest_os"))
    );
    let mut long = Vec::new();
    for field in [
        "0.1.0".to_owned(),
        "g".repeat(MAX_AGENT_INFO_STRING_LEN + 1),
    ] {
        long.extend_from_slice(&(field.len() as u16).to_le_bytes());
        long.extend_from_slice(field.as_bytes());
    }
    assert_eq!(
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, 118, &long),
        Err(WireError::InvalidField("agent_info.guest_os"))
    );

    // The layouts: a quiesce is the operation and then the timeout; a lifecycle is the event
    // byte, the operation, the wall time.
    let quiesce = |operation_id: u64, timeout_ms: u64| {
        [operation_id.to_le_bytes(), timeout_ms.to_le_bytes()].concat()
    };
    let lifecycle = |event: u8, operation_id: u64, wall_time_unix_ns: u64| {
        let mut payload = vec![event];
        payload.extend_from_slice(&operation_id.to_le_bytes());
        payload.extend_from_slice(&wall_time_unix_ns.to_le_bytes());
        payload
    };
    let decode = |msg_type, payload: &[u8]| {
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, msg_type, payload)
    };
    assert_eq!(
        decode(119, &quiesce(7, 250)),
        Ok(RuntimeControlMessage::Quiesce {
            operation_id: 7,
            timeout_ms: 250
        })
    );
    assert_eq!(
        decode(121, &lifecycle(2, 7, 9)),
        Ok(RuntimeControlMessage::Lifecycle {
            event: LifecycleEvent::Continued,
            operation_id: 7,
            wall_time_unix_ns: 9
        })
    );

    for timeout_ms in [0, MAX_QUIESCE_TIMEOUT_MS + 1] {
        let refused = WireError::InvalidField("quiesce.timeout_ms");
        let msg = RuntimeControlMessage::Quiesce {
            operation_id: 7,
            timeout_ms,
        };
        assert_eq!(msg.encode_frame(0), Err(refused.clone()));
        assert_eq!(decode(119, &quiesce(7, timeout_ms)), Err(refused));
    }

    // Operation zero names nothing, on a quiesce and on every lifecycle event.
    let no_quiesce_operation = WireError::InvalidField("quiesce.operation_id");
    assert_eq!(
        RuntimeControlMessage::Quiesce {
            operation_id: 0,
            timeout_ms: 250
        }
        .encode_frame(0),
        Err(no_quiesce_operation.clone())
    );
    assert_eq!(decode(119, &quiesce(0, 250)), Err(no_quiesce_operation));
    let no_lifecycle_operation = WireError::InvalidField("lifecycle.operation_id");
    for (byte, event) in [
        (0, LifecycleEvent::Resumed),
        (1, LifecycleEvent::Cloned),
        (2, LifecycleEvent::Continued),
    ] {
        assert_eq!(event as u8, byte);
        let msg = RuntimeControlMessage::Lifecycle {
            event,
            operation_id: 0,
            wall_time_unix_ns: 9,
        };
        assert_eq!(msg.encode_frame(0), Err(no_lifecycle_operation.clone()));
        assert_eq!(
            decode(121, &lifecycle(byte, 0, 9)),
            Err(no_lifecycle_operation.clone())
        );
    }

    assert_eq!(
        decode(121, &lifecycle(3, 7, 9)),
        Err(WireError::InvalidDiscriminant {
            field: "lifecycle.event",
            value: 3
        })
    );
}

#[test]
fn warden_guest_ready_roundtrip_and_version_gating() {
    let msg = RuntimeControlMessage::GuestReady;

    for version in [PROTOCOL_VERSION, PROTOCOL_VERSION] {
        let frame = msg
            .encode_frame_with_version(version, 0)
            .expect("encode GuestReady");
        assert_eq!(frame.len(), FrameHeader::WIRE_LEN);
        let (hdr, decoded) =
            RuntimeControlMessage::decode_frame(&frame).expect("decode GuestReady");
        assert_eq!(hdr.version, version);
        assert_eq!(hdr.msg_type, 117);
        assert_eq!(hdr.payload_len, 0);
        assert_eq!(hdr.correlation_id, 0);
        assert_eq!(decoded, msg);
        assert_eq!(
            RuntimeControlMessage::decode_payload(version, 117, &[]),
            Ok(RuntimeControlMessage::GuestReady)
        );
    }

    let default_frame = msg.encode_frame(0).expect("default encode GuestReady");
    assert_eq!(
        default_frame,
        msg.encode_frame_with_version(PROTOCOL_VERSION, 0).unwrap()
    );

    // Rejected on encode and decode at v1 and unsupported versions.
    for bad in [0u16, 1, PROTOCOL_VERSION + 1] {
        assert_eq!(
            msg.encode_frame_with_version(bad, 0),
            Err(WireError::UnsupportedVersion(bad))
        );
        assert_eq!(
            RuntimeControlMessage::decode_payload(bad, 117, &[]),
            Err(WireError::UnsupportedVersion(bad))
        );
    }

    // Any non-empty payload is rejected as trailing bytes.
    assert_eq!(
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, 117, &[1]),
        Err(WireError::TrailingBytes(1))
    );
    assert_eq!(
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, 117, &[1, 2]),
        Err(WireError::TrailingBytes(2))
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn binary_version_and_scheduling_default_constants() {
    use rvisor_protocol::{
        BINARY_VERSION, BINARY_VERSION_TAG, DEFAULT_ATTACH_TICKET_TTL_MS, MIN_DISK_MIB,
        MIN_RAM_MIB, MIN_VCPU_MILLIS,
    };

    assert_eq!(BINARY_VERSION, 1);
    assert_eq!(BINARY_VERSION_TAG, format!("v{BINARY_VERSION}"));
    assert_eq!(MIN_VCPU_MILLIS, 125);
    assert_eq!(MIN_RAM_MIB, 256);
    assert_eq!(MIN_DISK_MIB, 10_240);
    assert_eq!(DEFAULT_ATTACH_TICKET_TTL_MS, 60_000);
}

#[test]
fn job_id_region_local_shard_partitioning_and_wire_bytes() {
    use rvisor_protocol::{
        JOB_ID_LOCAL_SHARD_BITS, JOB_ID_LOCAL_SHARD_MASK, JOB_ID_REGION_BITS, MAX_JOB_LOCAL_SHARD,
        MAX_JOB_REGION_ID, pack_shard_id, shard_local_id, shard_region_id,
    };

    assert_eq!(JOB_ID_REGION_BITS, 6);
    assert_eq!(JOB_ID_LOCAL_SHARD_BITS, 10);
    assert_eq!(JOB_ID_REGION_BITS + JOB_ID_LOCAL_SHARD_BITS, 16);
    assert_eq!(MAX_JOB_REGION_ID, 63);
    assert_eq!(MAX_JOB_LOCAL_SHARD, 1023);
    assert_eq!(JOB_ID_LOCAL_SHARD_MASK, 0x03FF);
    assert_eq!(JobId::WIRE_LEN, 10);

    // Boundary and representative round-trips.
    for region_id in [0u8, 1, 31, MAX_JOB_REGION_ID] {
        for local_shard in [0u16, 1, 512, MAX_JOB_LOCAL_SHARD] {
            let shard = pack_shard_id(region_id, local_shard).unwrap();
            assert_eq!(shard_region_id(shard), region_id);
            assert_eq!(shard_local_id(shard), local_shard);

            let seq = 0x0123_4567_89AB_CDEFu64 ^ (u64::from(shard) << 16);
            let job = JobId::with_region(region_id, local_shard, seq).unwrap();
            assert_eq!(job, JobId::new(shard, seq));
            assert_eq!(job.region_id(), region_id);
            assert_eq!(job.local_shard(), local_shard);
            assert_eq!(job.sequence, seq);

            // Exact 10-byte wire layout preserved.
            let bytes = job.to_le_bytes();
            assert_eq!(bytes.len(), 10);
            assert_eq!(&bytes[0..2], &shard.to_le_bytes());
            assert_eq!(&bytes[2..10], &seq.to_le_bytes());
            assert_eq!(JobId::from_le_bytes(bytes), job);
        }
    }

    // Single-region shards (0..=1023) naturally decode with region_id == 0.
    for legacy_shard in [0u16, 7, 1023] {
        let job = JobId::new(legacy_shard, 42);
        assert_eq!(job.region_id(), 0);
        assert_eq!(job.local_shard(), legacy_shard);
        assert_eq!(JobId::with_region(0, legacy_shard, 42), Ok(job));
    }

    // Out-of-range region_id or local_shard rejected with InvalidField.
    for bad_region in [MAX_JOB_REGION_ID + 1, 100, u8::MAX] {
        assert!(matches!(
            pack_shard_id(bad_region, 0),
            Err(WireError::InvalidField(_))
        ));
        assert!(matches!(
            JobId::with_region(bad_region, 0, 1),
            Err(WireError::InvalidField(_))
        ));
    }
    for bad_local in [MAX_JOB_LOCAL_SHARD + 1, 4096, u16::MAX] {
        assert!(matches!(
            pack_shard_id(0, bad_local),
            Err(WireError::InvalidField(_))
        ));
        assert!(matches!(
            JobId::with_region(0, bad_local, 1),
            Err(WireError::InvalidField(_))
        ));
    }
}

#[test]
fn create_flags_sensitive_bit_and_reserved_bits() {
    let base = CreateFlags::new(
        CreateMode::Create,
        JobTier::Spot,
        PreemptionOutcome::Stop,
        true,
    );
    assert!(!base.is_sensitive());
    assert_eq!(base.raw() & (1 << 2), 0);
    assert_eq!(base.validate(), Ok(()));

    let sensitive = base.with_sensitive(true);
    assert!(sensitive.is_sensitive());
    assert_eq!(sensitive.raw(), base.raw() | (1 << 2));
    assert_eq!(sensitive.mode(), CreateMode::Create);
    assert_eq!(sensitive.tier(), Ok(JobTier::Spot));
    assert_eq!(sensitive.preemption_outcome(), Ok(PreemptionOutcome::Stop));
    assert!(sensitive.region_pinned());
    assert_eq!(sensitive.validate(), Ok(()));

    let cleared = sensitive.with_sensitive(false);
    assert!(!cleared.is_sensitive());
    assert_eq!(cleared, base);

    // Round-trip through JobCreateRequest::encode / decode for both false and true.
    for is_sensitive in [false, true] {
        let mut req = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0);
        req.flags = base.with_sensitive(is_sensitive);
        let bytes = req.encode().unwrap();
        let decoded = JobCreateRequest::decode(&bytes).unwrap();
        assert_eq!(decoded, req);
        assert_eq!(decoded.flags.is_sensitive(), is_sensitive);
    }

    // Bit 5: allow_gpu_cross_driver_resume (default off, opt-in on).
    assert!(!base.allow_gpu_cross_driver_resume());
    for allow_cross_driver in [false, true] {
        let mut req = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0);
        req.flags = base.with_allow_gpu_cross_driver_resume(allow_cross_driver);
        let bytes = req.encode().unwrap();
        let decoded = JobCreateRequest::decode(&bytes).unwrap();
        assert_eq!(decoded, req);
        assert_eq!(
            decoded.flags.allow_gpu_cross_driver_resume(),
            allow_cross_driver
        );
    }

    // Reserved bits 6..=7 and 20..=31 must still be rejected on validate(), encode(), and decode().
    let valid_wire = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0)
        .encode()
        .unwrap();
    for bit in (6u32..=7).chain(20u32..=31) {
        let bad_flags = CreateFlags(sensitive.raw() | (1u32 << bit));
        assert_eq!(
            bad_flags.validate(),
            Err(WireError::NonZeroReserved("create_flags")),
            "reserved bit {bit} must be rejected"
        );

        let mut req = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0);
        req.flags = bad_flags;
        assert_eq!(
            req.encode(),
            Err(WireError::NonZeroReserved("create_flags")),
            "encode must reject reserved bit {bit}"
        );

        let mut wire = valid_wire;
        wire[112..116].copy_from_slice(&bad_flags.raw().to_le_bytes());
        assert_eq!(
            JobCreateRequest::decode(&wire),
            Err(WireError::NonZeroReserved("create_flags")),
            "decode must reject reserved bit {bit}"
        );
    }
}

#[test]
fn create_flags_claims_manifest_is_bit_4_of_a_create_that_names_a_manifest() {
    let base = CreateFlags::new(
        CreateMode::Create,
        JobTier::Spot,
        PreemptionOutcome::Stop,
        false,
    );
    assert!(!base.claims_manifest());
    let claims = base.with_claims_manifest(true);
    assert_eq!(claims.raw(), base.raw() | (1 << 4));
    assert!(claims.claims_manifest());
    assert_eq!(claims.validate(), Ok(()));
    assert_eq!(
        (claims.tier(), claims.preemption_outcome()),
        (Ok(JobTier::Spot), Ok(PreemptionOutcome::Stop))
    );
    assert_eq!(claims.with_claims_manifest(false), base);

    let mut req = compute_request(JobKind::Sandbox, JobTier::Spot, 0);
    req.flags = claims;
    let wire = req.encode().unwrap();
    assert_eq!(wire[112] & 0x10, 0x10);
    let decoded = JobCreateRequest::decode(&wire).unwrap();
    assert_eq!(decoded, req);
    assert!(decoded.flags.claims_manifest());

    // A claim needs a manifest to claim.
    let no_manifest = WireError::InvalidField(
        "create_flags.claims_manifest on a create requires a non-zero manifest_digest",
    );
    req.manifest_digest = [0; 32];
    assert_eq!(req.encode(), Err(no_manifest.clone()));
    let mut bare_wire = wire;
    bare_wire[32..64].fill(0);
    assert_eq!(JobCreateRequest::decode(&bare_wire), Err(no_manifest));

    // The record a job holds after a resume keeps the bit and the request of the create that
    // made the job, so it still says how the job was made. It claims nothing, so it needs no
    // manifest for the bit's sake.
    let resume = CreateFlags::new(
        CreateMode::Resume,
        JobTier::Spot,
        PreemptionOutcome::Stop,
        false,
    )
    .with_claims_manifest(true);
    assert_eq!(resume.validate(), Ok(()));
    for manifest in [[0xA7; 32], [0; 32]] {
        let resumed = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            flags: resume,
            job_id: JobId::new(0, 7),
            manifest_digest: manifest,
            origin_request_id: [0xC4; 16],
            ..req
        };
        let wire = resumed.encode().unwrap();
        assert_eq!(wire[224..240], [0xC4; 16]);
        let decoded = JobCreateRequest::decode(&wire).unwrap();
        assert_eq!(decoded, resumed);
        assert!(decoded.flags.claims_manifest());
        assert_eq!(decoded.creating_request_id(), [0xC4; 16]);
        // A selector without a count is invalid.
        let mut past = wire;
        past[240] = 1;
        assert_eq!(
            JobCreateRequest::decode(&past),
            Err(WireError::InvalidField("gpu.kind"))
        );
    }

    // A create is its own origin and names no other.
    req.manifest_digest = [0xA7; 32];
    assert_eq!(req.creating_request_id(), req.request_id);
    let named = WireError::InvalidField("origin_request_id must be zero for CreateMode::Create");
    let mut create_wire = req.encode().unwrap();
    req.origin_request_id = [0xC4; 16];
    assert_eq!(req.encode(), Err(named.clone()));
    create_wire[224..240].fill(0xC4);
    assert_eq!(JobCreateRequest::decode(&create_wire), Err(named));
}

#[test]
fn canonical_mesh_ids_helper_sorts_dedups_and_rejects_invalid() {
    assert_eq!(MAX_MESH_MEMBERSHIPS, 4);
    assert_eq!(MESH_ID_BIT, 1u64 << 63);

    // Empty slice -> all zeros.
    assert_eq!(canonical_mesh_ids(&[]), Ok([0; 4]));

    let m1 = MESH_ID_BIT | 0x0010;
    let m2 = MESH_ID_BIT | 0x0020;
    let m3 = MESH_ID_BIT | 0x0030;
    let m4 = MESH_ID_BIT | 0x0040;
    let m5 = MESH_ID_BIT | 0x0050;

    // Single, unsorted, and deduplicated inputs.
    assert_eq!(canonical_mesh_ids(&[m3]), Ok([m3, 0, 0, 0]));
    assert_eq!(canonical_mesh_ids(&[m4, m1, m3, m2]), Ok([m1, m2, m3, m4]));
    assert_eq!(
        canonical_mesh_ids(&[m3, m1, m3, m2, m1]),
        Ok([m1, m2, m3, 0])
    );
    // 5 inputs collapsing to 4 unique IDs succeeds.
    assert_eq!(
        canonical_mesh_ids(&[m4, m2, m4, m1, m3]),
        Ok([m1, m2, m3, m4])
    );

    // More than 4 distinct IDs refused.
    assert!(matches!(
        canonical_mesh_ids(&[m1, m2, m3, m4, m5]),
        Err(WireError::InvalidField(_))
    ));

    // Zero or any ID without bit 63 set refused.
    for bad in [0u64, 1, 0x7FFF_FFFF_FFFF_FFFF] {
        assert!(matches!(
            canonical_mesh_ids(&[bad]),
            Err(WireError::InvalidField(_))
        ));
        assert!(matches!(
            canonical_mesh_ids(&[m1, bad]),
            Err(WireError::InvalidField(_))
        ));
    }
}

#[test]
fn create_record_mesh_ids_non_canonical_forms_refused() {
    let m1 = MESH_ID_BIT | 1;
    let m2 = MESH_ID_BIT | 2;
    let m3 = MESH_ID_BIT | 3;

    let valid_forms = [
        [0, 0, 0, 0],
        [m1, 0, 0, 0],
        [m1, m2, 0, 0],
        [m1, m2, m3, 0],
        [m1, m2, m3, MESH_ID_BIT | 4],
    ];
    for meshes in valid_forms {
        assert_eq!(validate_mesh_ids(&meshes), Ok(()));
        let mut req = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0);
        req.mesh_ids = meshes;
        assert_eq!(req.validate(), Ok(()));
        let wire = req.encode().unwrap();
        assert_eq!(JobCreateRequest::decode(&wire).unwrap(), req);
    }

    let invalid_forms = [
        // Duplicate IDs.
        [m1, m1, 0, 0],
        [m1, m2, m2, 0],
        [m1, m2, m3, m3],
        // Unsorted / descending.
        [m2, m1, 0, 0],
        [m1, m3, m2, 0],
        // Zero before or between used IDs.
        [0, m1, 0, 0],
        [m1, 0, m2, 0],
        [0, 0, 0, m1],
        // Missing bit 63.
        [1, 0, 0, 0],
        [m1, 2, 0, 0],
        [m1, m2, 0x7FFF_FFFF_FFFF_FFFF, 0],
    ];
    let base_wire = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0)
        .encode()
        .unwrap();
    for bad in invalid_forms {
        assert!(
            matches!(validate_mesh_ids(&bad), Err(WireError::InvalidField(_))),
            "validate_mesh_ids must reject {bad:#x?}"
        );
        let mut req = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0);
        req.mesh_ids = bad;
        assert!(
            matches!(req.validate(), Err(WireError::InvalidField(_))),
            "validate must reject {bad:#x?}"
        );
        assert!(
            matches!(req.encode(), Err(WireError::InvalidField(_))),
            "encode must reject {bad:#x?}"
        );
        let mut wire = base_wire;
        for (i, id) in bad.iter().enumerate() {
            let start = 176 + i * 8;
            wire[start..start + 8].copy_from_slice(&id.to_le_bytes());
        }
        assert!(
            matches!(
                JobCreateRequest::decode(&wire),
                Err(WireError::InvalidField(_))
            ),
            "decode must reject {bad:#x?}"
        );
    }
}

#[test]
fn all_three_records_reject_every_truncation_trailing_bytes_and_every_reserved_byte() {
    let create = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 1,
        tenant_id: 9,
        request_id: [0x11; 16],
        manifest_digest: [0x22; 32],
        spec_digest: [0x33; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::Spot,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 2,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 42,
        mesh_ids: [MESH_ID_BIT | 1, MESH_ID_BIT | 9, 0, 0],
        attribution_id: [0x77; 16],
        origin_request_id: [0; 16],
    };
    let create_wire = create.encode().unwrap();
    for len in 0..JobCreateRequest::WIRE_LEN {
        assert_eq!(
            JobCreateRequest::decode(&create_wire[..len]),
            Err(WireError::BufferTooShort {
                expected: JobCreateRequest::WIRE_LEN,
                actual: len,
            }),
            "create truncation at {len}"
        );
    }
    for extra in [1usize, 4] {
        let mut extended = create_wire.to_vec();
        extended.resize(JobCreateRequest::WIRE_LEN + extra, 0);
        assert_eq!(
            JobCreateRequest::decode(&extended),
            Err(WireError::TrailingBytes(extra)),
            "create trailing {extra}"
        );
    }
    for idx in (149..152).chain(172..176) {
        let mut dirty = create_wire;
        dirty[idx] = 0x80;
        assert_eq!(
            JobCreateRequest::decode(&dirty),
            Err(WireError::NonZeroReserved("create_record.reserved")),
            "create reserved byte {idx}"
        );
    }

    let placement = PlacementRecord::assigned(
        JobId::new(1, 2),
        10,
        Attempt(1),
        PlacementEpoch(3),
        4,
        5,
        1_900_000_000_123,
    );
    let placement_wire = placement.encode().unwrap();
    for len in 0..PlacementRecord::WIRE_LEN {
        assert_eq!(
            PlacementRecord::decode(&placement_wire[..len]),
            Err(WireError::BufferTooShort {
                expected: PlacementRecord::WIRE_LEN,
                actual: len,
            }),
            "placement truncation at {len}"
        );
    }
    for extra in [1usize, 4] {
        let mut extended = placement_wire.to_vec();
        extended.resize(PlacementRecord::WIRE_LEN + extra, 0);
        assert_eq!(
            PlacementRecord::decode(&extended),
            Err(WireError::TrailingBytes(extra)),
            "placement trailing {extra}"
        );
    }
    for idx in (5..8).chain(60..64) {
        let mut dirty = placement_wire;
        dirty[idx] = 0x01;
        assert_eq!(
            PlacementRecord::decode(&dirty),
            Err(WireError::NonZeroReserved("placement_record.reserved")),
            "placement reserved byte {idx}"
        );
    }

    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(1, 2),
        reason: ExitReason::Exited,
        worker_id: 10,
        epoch: PlacementEpoch(3),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_900_000_001_000,
        cpu_usec_total: 42_000,
        mem_byte_ms_total: 99_000_000,
    };
    let exit_wire = exit.encode().unwrap();
    for len in 0..ExitRecord::WIRE_LEN {
        assert_eq!(
            ExitRecord::decode(&exit_wire[..len]),
            Err(WireError::BufferTooShort {
                expected: ExitRecord::WIRE_LEN,
                actual: len,
            }),
            "exit truncation at {len}"
        );
    }
    for extra in [1usize, 4] {
        let mut extended = exit_wire.to_vec();
        extended.resize(ExitRecord::WIRE_LEN + extra, 0);
        assert_eq!(
            ExitRecord::decode(&extended),
            Err(WireError::TrailingBytes(extra)),
            "exit trailing {extra}"
        );
    }
    for idx in 5..8 {
        let mut dirty = exit_wire;
        dirty[idx] = 0x01;
        assert_eq!(
            ExitRecord::decode(&dirty),
            Err(WireError::NonZeroReserved("exit_record.reserved")),
            "exit reserved byte {idx}"
        );
    }
}

#[test]
fn golden_bytes_for_fully_populated_v2_records() {
    let create = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Function,
        runtime: JobRuntime::Warden,
        shape_class: 0x0102_0304,
        tenant_id: 0x0102_0304_0506_0708,
        request_id: [
            0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D,
            0x1E, 0x1F,
        ],
        manifest_digest: [
            0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D,
            0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B,
            0x3C, 0x3D, 0x3E, 0x3F,
        ],
        spec_digest: [
            0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D,
            0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B,
            0x5C, 0x5D, 0x5E, 0x5F,
        ],
        cpu_millis: 2000,
        memory_mib: 1024,
        deadline_unix_ms: 0x0000_01A2_B3C4_D5E6,
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::Batch,
            PreemptionOutcome::Stop,
            true,
        )
        .with_sensitive(true),
        policy_id: 0x1122_3344,
        affinity_hint: AffinityHint {
            worker_id: 0x0102_0304_0506_0708,
            az_id: 0x0A0B_0C0D,
            region_id: 0x0E0F,
            flags: 0x0001,
        },
        job_id: JobId::new(0x0102, 0x0807_0605_0403_0201),
        batch_start_deadline_unix_ms: 0x0000_01A2_B3C4_0001,
        expected_incarnation: 9,
        environment_id: 0xAABB_CCDD,
        mesh_ids: [
            MESH_ID_BIT | 1,
            MESH_ID_BIT | 2,
            MESH_ID_BIT | 3,
            MESH_ID_BIT | 4,
        ],
        attribution_id: [
            0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD,
            0xAE, 0xAF,
        ],
        origin_request_id: [0; 16],
    };
    let expected_create: [u8; 256] = [
        // 0..16: version(2), blob_tag(1), kind(1), shape_class(4), tenant_id(8)
        0x02, 0x00, 0x81, 0x02, 0x04, 0x03, 0x02, 0x01, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02,
        0x01, // 16..32: request_id
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E,
        0x1F, // 32..64: manifest_digest
        0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E,
        0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D,
        0x3E, 0x3F, // 64..96: spec_digest
        0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E,
        0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B, 0x5C, 0x5D,
        0x5E, 0x5F, // 96..112: cpu_millis(4), memory_mib(4), deadline_unix_ms(8)
        0xD0, 0x07, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0xE6, 0xD5, 0xC4, 0xB3, 0xA2, 0x01, 0x00,
        0x00, // 112..120: flags(4), policy_id(4)
        0x07, 0x02, 0x01, 0x00, 0x44, 0x33, 0x22, 0x11, // 120..136: affinity_hint(16)
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x0D, 0x0C, 0x0B, 0x0A, 0x0F, 0x0E, 0x01,
        0x00, // 136..152: job_id(10), runtime(1), reserved(5)
        0x02, 0x01, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, // 152..168: batch_start_deadline_unix_ms(8), expected_incarnation(8)
        0x01, 0x00, 0xC4, 0xB3, 0xA2, 0x01, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, // 168..176: environment_id(4), reserved(4)
        0xDD, 0xCC, 0xBB, 0xAA, 0x00, 0x00, 0x00, 0x00, // 176..208: mesh_ids(32)
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x80, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x80, // 208..224: attribution_id(16)
        0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
        0xAF, // 224..256: origin_request_id(16), reserved(16)
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    assert_eq!(create.encode().unwrap(), expected_create);
    let old = JobCreateRequest::decode(&expected_create).unwrap();
    assert_eq!(
        (old.gpu_count, old.gpu_kind),
        (0, rvisor_protocol::GpuKind::ANY)
    );
    assert_eq!(old, create);

    let placement = PlacementRecord {
        record_version: RECORD_VERSION,
        kind: PlacementKind::MoveIntent,
        job_id: JobId::new(0x0304, 0x0102_0304_0506_0708),
        worker_id: 0x1112_1314_1516_1718,
        epoch: PlacementEpoch(0x2122_2324_2526_2728),
        network_id: 0x3132_3334_3536_3738,
        egress_block: 0x4142_4344_4546_4748,
        attempt: Attempt(0x5152_5354),
        placed_at_unix_ms: 0x6162_6364_6566_6768,
    };
    let expected_placement: [u8; 64] = [
        // 0..8: version(2), shard(2), kind(1), reserved(3)
        0x02, 0x00, 0x04, 0x03, 0x01, 0x00, 0x00, 0x00, // 8..16: sequence
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // 16..24: worker_id
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // 24..32: epoch
        0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // 32..40: network_id
        0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31, // 40..48: egress_block
        0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42,
        0x41, // 48..64: attempt(4), placed_at_unix_ms(8), reserved(4)
        0x54, 0x53, 0x52, 0x51, 0x68, 0x67, 0x66, 0x65, 0x64, 0x63, 0x62, 0x61, 0x00, 0x00, 0x00,
        0x00,
    ];
    assert_eq!(placement.encode().unwrap(), expected_placement);
    assert_eq!(
        PlacementRecord::decode(&expected_placement).unwrap(),
        placement
    );

    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(0x0506, 0x0102_0304_0506_0708),
        reason: ExitReason::Signaled,
        worker_id: 0x1112_1314_1516_1718,
        epoch: PlacementEpoch(0x2122_2324_2526_2728),
        attempt: Attempt(0x3132_3334),
        exit_code: -9,
        exited_at_unix_ms: 0x4142_4344_4546_4748,
        cpu_usec_total: 0x5152_5354_5556_5758,
        mem_byte_ms_total: 0x6162_6364_6566_6768,
    };
    let expected_exit: [u8; 64] = [
        // 0..8: version(2), shard(2), reason(1), reserved(3)
        0x02, 0x00, 0x06, 0x05, 0x01, 0x00, 0x00, 0x00, // 8..16: sequence
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // 16..24: worker_id
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // 24..32: epoch
        0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // 32..40: attempt(4), exit_code(4)
        0x34, 0x33, 0x32, 0x31, 0xF7, 0xFF, 0xFF, 0xFF, // 40..48: exited_at_unix_ms
        0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42, 0x41, // 48..56: cpu_usec_total
        0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51, // 56..64: mem_byte_ms_total
        0x68, 0x67, 0x66, 0x65, 0x64, 0x63, 0x62, 0x61,
    ];
    assert_eq!(exit.encode().unwrap(), expected_exit);
    assert_eq!(ExitRecord::decode(&expected_exit).unwrap(), exit);
}

#[test]
fn join_request_tunnel_addr_roundtrip_truncation_and_bounds() {
    let base_probe = |gpu_classes: Vec<GpuSlotClass>| HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x33; 32],
        total_memory_mib: 16384,
        total_cpu_millis: 8000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: u16::try_from(gpu_classes.len()).unwrap(),
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0x44; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes,
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    };

    // Round-trip across every join frame version (1..=3 and PROTOCOL_VERSION = 4)
    // for empty, IPv4, and IPv6 tunnel_addr values.
    for version in [
        PROTOCOL_VERSION,
        PROTOCOL_VERSION,
        PROTOCOL_VERSION,
        PROTOCOL_VERSION,
    ] {
        for tunnel_addr in ["", "10.20.0.7:45000", "[fd00::7]:45000"] {
            let gpu_classes = if version >= PROTOCOL_VERSION {
                vec![GpuSlotClass {
                    class: GpuClass {
                        pci_vendor_id: 0x10de,
                        pci_device_id: 0x2330,
                        memory_mib: 81_920,
                        driver_version: "580.105.08".into(),
                        mig_profile: String::new(),
                    },
                    model: "NVIDIA H100".into(),
                    count: 1,
                }]
            } else {
                Vec::new()
            };
            let msg = WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
                identity: "worker-tunnel".into(),
                listen_addr: "10.20.0.7:41234".into(),
                tunnel_addr: tunnel_addr.into(),
                probe: base_probe(gpu_classes),
            });
            let frame = msg
                .encode_frame_with_version(version, 99)
                .expect("encode join frame");
            let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode join frame");
            assert_eq!(hdr.version, version);
            assert_eq!(hdr.correlation_id, 99);
            assert_eq!(decoded, msg);
        }
    }

    // Truncation at every byte offset of the payload fails with BufferTooShort.
    let sample = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "worker-trunc".into(),
        listen_addr: "10.20.0.7:41234".into(),
        tunnel_addr: "10.20.0.7:45000".into(),
        probe: base_probe(Vec::new()),
    });
    let frame = sample.encode_frame(1).expect("encode sample");
    let header_len = FrameHeader::WIRE_LEN;
    let payload = &frame[header_len..];
    for cut in 0..payload.len() {
        let mut truncated = frame[..header_len + cut].to_vec();
        truncated[8..12].copy_from_slice(&(cut as u32).to_le_bytes());
        assert!(
            matches!(
                WorkerMessage::decode_frame(&truncated),
                Err(WireError::BufferTooShort { .. })
            ),
            "expected BufferTooShort at payload cut {cut}"
        );
    }

    // Invalid UTF-8 bytes inside tunnel_addr are rejected with the field name.
    let mut bad_utf8 = frame.clone();
    // Payload layout: min(2) + max(2) + identity(2 + 12) + listen_addr(2 + 15) + tunnel_len(2) + tunnel_bytes
    let tunnel_bytes_offset = header_len + 2 + 2 + (2 + 12) + (2 + 15) + 2;
    assert_eq!(
        &bad_utf8[tunnel_bytes_offset..tunnel_bytes_offset + 15],
        b"10.20.0.7:45000"
    );
    bad_utf8[tunnel_bytes_offset] = 0xff;
    assert_eq!(
        WorkerMessage::decode_frame(&bad_utf8),
        Err(WireError::InvalidField("join_request.tunnel_addr"))
    );

    // String length bounds match listen_addr (u16::MAX accepted, u16::MAX + 1 rejected).
    let max_len_join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w".into(),
        listen_addr: "127.0.0.1:4000".into(),
        tunnel_addr: "a".repeat(u16::MAX as usize),
        probe: base_probe(Vec::new()),
    });
    let max_frame = max_len_join.encode_frame(2).expect("u16::MAX must encode");
    let (_, decoded) = WorkerMessage::decode_frame(&max_frame).expect("u16::MAX must decode");
    assert_eq!(decoded, max_len_join);

    let over_len_join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w".into(),
        listen_addr: "127.0.0.1:4000".into(),
        tunnel_addr: "a".repeat(u16::MAX as usize + 1),
        probe: base_probe(Vec::new()),
    });
    assert_eq!(
        over_len_join.encode_frame(3),
        Err(WireError::InvalidField("string_len"))
    );
}

#[test]
fn worker_protocol_refuses_versions_1_through_6_at_header_decode_for_every_message_type() {
    assert_eq!(PROTOCOL_VERSION, 7);
    assert_eq!(PROTOCOL_VERSION, 7);

    // Every WorkerMessage tag (1..=26) and RuntimeControlMessage tag (100..=116)
    // must be refused by FrameHeader::decode at versions 0..=6 and 8
    // BEFORE any payload bytes are inspected.
    let all_msg_types: Vec<u16> = (1..=26).chain(100..=116).collect();
    for version in [0u16, 1, 2, 3, 4, 5, 6, 8] {
        for &msg_type in &all_msg_types {
            let hdr = FrameHeader {
                version,
                msg_type,
                payload_len: 0,
                correlation_id: 7,
            }
            .encode();
            assert_eq!(
                FrameHeader::decode(&hdr),
                Err(WireError::UnsupportedVersion(version)),
                "FrameHeader::decode accepted version {version} msg_type {msg_type}"
            );
            assert_eq!(
                WorkerMessage::decode_frame(&hdr),
                Err(WireError::UnsupportedVersion(version)),
                "WorkerMessage::decode_frame accepted version {version} msg_type {msg_type}"
            );
            assert_eq!(
                RuntimeControlMessage::decode_frame(&hdr),
                Err(WireError::UnsupportedVersion(version)),
                "RuntimeControlMessage::decode_frame accepted version {version} msg_type {msg_type}"
            );
        }
    }
}

#[test]
fn old_v4_join_request_without_tunnel_addr_is_refused_by_version_not_misparsed() {
    // Build a hand-crafted pre-change v4 JoinRequest body WITHOUT `tunnel_addr`:
    // min_proto(2) + max_proto(2) + identity + listen_addr + probe + gpu_classes(0).
    let mut payload = Vec::new();
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.extend_from_slice(&3u16.to_le_bytes());
    let identity = b"old-worker";
    payload.extend_from_slice(&(identity.len() as u16).to_le_bytes());
    payload.extend_from_slice(identity);
    let listen = b"10.0.0.1:9000";
    payload.extend_from_slice(&(listen.len() as u16).to_le_bytes());
    payload.extend_from_slice(listen);
    // No tunnel_addr — probe starts immediately with arch = X86_64 (2) and fingerprint.
    payload.push(HostArch::X86_64 as u8);
    payload.extend_from_slice(&[0x33; 32]);
    payload.extend_from_slice(&16_384u32.to_le_bytes());
    payload.extend_from_slice(&8_000u32.to_le_bytes());
    payload.push(1); // has_kvm
    payload.push(0); // reclaimable
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(&0u16.to_le_bytes()); // gpu_count
    payload.extend_from_slice(&6u16.to_le_bytes()); // kernel_major
    payload.extend_from_slice(&18u16.to_le_bytes()); // kernel_minor
    payload.extend_from_slice(&4096u32.to_le_bytes());
    payload.push(47); // user_va_bits
    payload.extend_from_slice(&[0x44; 32]); // warden_build_digest
    payload.extend_from_slice(&0u16.to_le_bytes()); // gpu_classes.len() == 0

    let hdr = FrameHeader {
        version: 4,
        msg_type: 1, // MSG_JOIN_REQ
        payload_len: payload.len() as u32,
        correlation_id: 99,
    }
    .encode();
    let mut frame = Vec::with_capacity(FrameHeader::WIRE_LEN + payload.len());
    frame.extend_from_slice(&hdr);
    frame.extend_from_slice(&payload);

    // Must be rejected at header decode as UnsupportedVersion(4), never misparsed into
    // BufferTooShort / InvalidField / InvalidDiscriminant.
    assert_eq!(
        FrameHeader::decode(&frame),
        Err(WireError::UnsupportedVersion(4))
    );
    assert_eq!(
        WorkerMessage::decode_frame(&frame),
        Err(WireError::UnsupportedVersion(4))
    );
    assert_eq!(
        WorkerMessage::decode_payload(4, 1, &payload),
        Err(WireError::UnsupportedVersion(4))
    );
}

#[test]
fn gpu_request_record_layout_and_validation() {
    let mut req = compute_request(JobKind::Sandbox, JobTier::Spot, 0);
    req.gpu_count = 258;
    req.gpu_kind = rvisor_protocol::GpuKind::new("H100").unwrap();
    let wire = req.encode().unwrap();
    assert_eq!(wire[147..149], [2, 1]);
    assert_eq!(&wire[240..244], b"h100");
    assert_eq!(JobCreateRequest::decode(&wire).unwrap(), req);
    for (offset, byte) in [(240, b'H'), (245, b'x'), (240, 0xff)] {
        let mut bad = wire;
        bad[offset] = byte;
        assert!(JobCreateRequest::decode(&bad).is_err());
    }
    let mut bad = wire;
    bad[147..149].fill(0);
    assert!(JobCreateRequest::decode(&bad).is_err());
}

#[test]
fn gpu_request_spawn_item_roundtrip_and_validation() {
    let item = SpawnItem {
        gpu_count: 2,
        gpu_kind: rvisor_protocol::GpuKind::new("L40S").unwrap(),
        request_id: [9; 16],
        job_id: JobId::new(2, 11),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xDD; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let msg = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(3),
        lease_term: LeaseTerm(4),
        items: vec![item.clone()],
    });
    let frame = msg.encode_frame(77).unwrap();
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
    assert_eq!(hdr.version, PROTOCOL_VERSION);
    assert_eq!(decoded, msg);

    // Non-empty gpu_kind with gpu_count == 0 must fail on encode.
    let mut zero_count = item;
    zero_count.gpu_count = 0;
    let bad_msg = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(3),
        lease_term: LeaseTerm(4),
        items: vec![zero_count],
    });
    assert!(bad_msg.encode_frame(78).is_err());

    // Corrupted wire bytes (gpu_count[2] + gpu_kind[16] followed by 4-byte sealed_secrets length
    // and 1-byte vivid_cpu_tag length) must fail on decode: uppercase, non-zero trailing byte,
    // non-graphic byte, and zero count.
    let gpu_base = frame.len() - 23;
    for (rel, byte) in [(2, b'L'), (7, b'x'), (2, 0xff)] {
        let mut bad = frame.clone();
        bad[gpu_base + rel] = byte;
        assert!(WorkerMessage::decode_frame(&bad).is_err());
    }
    let mut bad_zero = frame;
    bad_zero[gpu_base..gpu_base + 2].fill(0);
    assert!(WorkerMessage::decode_frame(&bad_zero).is_err());
}

#[test]
fn spawn_item_sealed_secrets_roundtrip_bounds_and_debug_redaction() {
    use rvisor_protocol::MAX_SEALED_SECRETS_BYTES;

    let secret_bytes = b"AEAD-CIPHERTEXT-DO-NOT-PRINT-12345".to_vec();
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [11; 16],
        job_id: JobId::new(4, 21),
        attempt: Attempt(2),
        epoch: PlacementEpoch(5),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits::default(),
        deadline_unix_ms: 999,
        tenant_id: 42,
        environment_id: 1,
        mesh_ids: [0; 4],
        sealed_secrets: secret_bytes.clone(),
        vivid_cpu_tag: None,
    };

    let dbg = format!("{item:?}");
    assert!(
        dbg.contains(&format!("sealed_secrets_len: {}", secret_bytes.len())),
        "expected sealed_secrets_len in Debug output: {dbg}"
    );
    assert!(
        !dbg.contains("DO-NOT-PRINT"),
        "SpawnItem Debug must never print raw sealed_secrets bytes: {dbg}"
    );

    let msg = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item.clone()],
    });
    let frame = msg.encode_frame(1).expect("encode sealed_secrets");
    let (_, decoded) = WorkerMessage::decode_frame(&frame).expect("decode sealed_secrets");
    assert_eq!(decoded, msg);

    let mut oversized = item;
    oversized.sealed_secrets = vec![0xAB; MAX_SEALED_SECRETS_BYTES + 1];
    let bad_msg = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![oversized],
    });
    assert_eq!(
        bad_msg.encode_frame(2),
        Err(WireError::InvalidField("spawn_item.sealed_secrets"))
    );
}

#[test]
fn wave2b_warden_control_messages_roundtrip_discriminants_and_bounds() {
    use rvisor_protocol::{
        MAX_EXEC_BUFFER_BYTES, MAX_EXEC_OUTPUT_BYTES, MAX_FS_CHUNK_BYTES, RuntimeExec,
        RuntimeExecOutputSlice, RuntimeExecStart, RuntimeExecState, RuntimeExecStatus,
        RuntimeExecStreamEvent, RuntimeExecStreamKind, RuntimeFsDirEntry, RuntimeFsFileKind,
        RuntimeFsRequest, RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent,
        RuntimeFsWatchEventKind, RuntimeMaintenanceKind, RuntimeMaintenanceNotice,
    };

    let sample_exec = RuntimeExec {
        argv: vec!["/bin/echo".into(), "hello".into()],
        env: vec![("FOO".into(), "BAR".into())],
        workdir: Some("/work".into()),
        timeout_ms: 5_000,
    };

    let samples: Vec<(u16, RuntimeControlMessage)> = vec![
        (
            123,
            RuntimeControlMessage::NotifyMaintenance(RuntimeMaintenanceNotice {
                id: "maint-1".into(),
                kind: RuntimeMaintenanceKind::Terminate,
                grace_ms: 30_000,
                reason: Some("quota_exhausted".into()),
            }),
        ),
        (
            123,
            RuntimeControlMessage::NotifyMaintenance(RuntimeMaintenanceNotice {
                id: "maint-2".into(),
                kind: RuntimeMaintenanceKind::Migrate,
                grace_ms: 5_000,
                reason: None,
            }),
        ),
        (124, RuntimeControlMessage::NotifyMaintenanceAck),
        (
            125,
            RuntimeControlMessage::ExecStart(RuntimeExecStart {
                exec: sample_exec,
                detached: true,
                stream: true,
                max_output_buffer_bytes: MAX_EXEC_BUFFER_BYTES,
                stdin: Some(b"hello stdin\n".to_vec()),
            }),
        ),
        (
            126,
            RuntimeControlMessage::ExecStarted {
                exec_id: 42,
                pid: 1001,
            },
        ),
        (127, RuntimeControlMessage::ExecPoll { exec_id: 42 }),
        (
            128,
            RuntimeControlMessage::ExecStatus(RuntimeExecStatus {
                exec_id: 42,
                state: RuntimeExecState::Exited {
                    exit_code: 137,
                    signal: Some(9),
                },
                stdout_bytes: 512,
                stderr_bytes: 16,
                stdout_dropped_bytes: 0,
                stderr_dropped_bytes: 4,
            }),
        ),
        (
            129,
            RuntimeControlMessage::ExecOutput {
                exec_id: 42,
                stdout_offset: 0,
                stderr_offset: 4,
                max_bytes: MAX_EXEC_OUTPUT_BYTES as u32,
            },
        ),
        (
            130,
            RuntimeControlMessage::ExecOutputSlice(RuntimeExecOutputSlice {
                exec_id: 42,
                stdout: b"out".to_vec(),
                stdout_offset: 0,
                stdout_next_offset: 3,
                stderr: b"err".to_vec(),
                stderr_offset: 4,
                stderr_next_offset: 7,
                done: true,
            }),
        ),
        (
            131,
            RuntimeControlMessage::ExecKill {
                exec_id: 42,
                signo: 15,
            },
        ),
        (132, RuntimeControlMessage::ExecKillAck),
        (
            133,
            RuntimeControlMessage::ExecSubscribe {
                exec_id: 42,
                stdout_offset: 3,
                stderr_offset: 7,
            },
        ),
        (
            134,
            RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                exec_id: 42,
                stream: RuntimeExecStreamKind::Stdout,
                offset: 3,
                data: b"more".to_vec(),
            }),
        ),
        (
            134,
            RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Truncated {
                exec_id: 42,
                stream: RuntimeExecStreamKind::Stderr,
                dropped_until: 128,
            }),
        ),
        (
            134,
            RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Done {
                exec_id: 42,
                state: RuntimeExecState::Failed {
                    code: -2,
                    message: "not found".into(),
                },
            }),
        ),
        (
            135,
            RuntimeControlMessage::FsRequest(RuntimeFsRequest::Stat {
                path: "/work/a".into(),
                follow_symlinks: false,
                as_root: true,
            }),
        ),
        (
            135,
            RuntimeControlMessage::FsRequest(RuntimeFsRequest::WriteOpen {
                path: "/work/b".into(),
                atomic: true,
                mode: 0o600,
                create_parents: true,
                as_root: false,
            }),
        ),
        (
            136,
            RuntimeControlMessage::FsResponse(RuntimeFsResponse::Stat(RuntimeFsStat {
                kind: RuntimeFsFileKind::Regular,
                size: 123,
                mode: 0o100_644,
                uid: 0,
                gid: 0,
                nlink: 1,
                ino: 7,
                atime_ns: 1,
                mtime_ns: 2,
                ctime_ns: 3,
                symlink_target: None,
            })),
        ),
        (
            136,
            RuntimeControlMessage::FsResponse(RuntimeFsResponse::Entries(vec![
                RuntimeFsDirEntry {
                    name: "b".into(),
                    kind: RuntimeFsFileKind::Regular,
                    ino: 8,
                    size: 10,
                    mode: 0o644,
                    mtime_ns: 2,
                },
            ])),
        ),
        (
            137,
            RuntimeControlMessage::FsDataChunk {
                stream_id: 9,
                data: vec![0xAB; 64],
                eof: true,
            },
        ),
        (
            138,
            RuntimeControlMessage::FsWriteChunk {
                stream_id: 10,
                data: vec![0xCD; 32],
                finish: false,
            },
        ),
        (139, RuntimeControlMessage::FsWriteAbort { stream_id: 10 }),
        (
            140,
            RuntimeControlMessage::FsWatchEvent(RuntimeFsWatchEvent {
                watch_id: 11,
                seq: 1,
                kind: RuntimeFsWatchEventKind::Created,
                path: "/work/b".into(),
                old_path: None,
                is_dir: false,
            }),
        ),
        (141, RuntimeControlMessage::FsWatchClose { watch_id: 11 }),
    ];

    for (msg_type, msg) in &samples {
        let frame = msg.encode_frame(55).unwrap();
        let (hdr, decoded) = RuntimeControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(
            (hdr.version, hdr.msg_type, hdr.correlation_id),
            (PROTOCOL_VERSION, *msg_type, 55)
        );
        assert_eq!(&decoded, msg);

        // Trailing bytes are rejected.
        let mut with_trailing = frame[FrameHeader::WIRE_LEN..].to_vec();
        with_trailing.push(0);
        assert_eq!(
            RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, *msg_type, &with_trailing),
            Err(WireError::TrailingBytes(1))
        );

        // Non-empty payloads fail cleanly when truncated by 1 byte.
        let payload = &frame[FrameHeader::WIRE_LEN..];
        if !payload.is_empty() {
            assert!(
                matches!(
                    RuntimeControlMessage::decode_payload(
                        PROTOCOL_VERSION,
                        *msg_type,
                        &payload[..payload.len() - 1]
                    ),
                    Err(WireError::BufferTooShort { .. })
                ),
                "truncated msg_type {msg_type} must fail with BufferTooShort"
            );
        }
    }

    // Bounds checks on decode for FsDataChunk / FsWriteChunk.
    let mut oversized_chunk = Vec::new();
    oversized_chunk.extend_from_slice(&1u64.to_le_bytes());
    oversized_chunk.extend_from_slice(&((MAX_FS_CHUNK_BYTES + 1) as u32).to_le_bytes());
    assert_eq!(
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, 137, &oversized_chunk),
        Err(WireError::InvalidField("fs_data_chunk.data"))
    );
    assert_eq!(
        RuntimeControlMessage::decode_payload(PROTOCOL_VERSION, 138, &oversized_chunk),
        Err(WireError::InvalidField("fs_write_chunk.data"))
    );
}
