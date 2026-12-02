#![forbid(unsafe_code)]

use rvisor_protocol::{
    AdmitDecision, AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CancelRequest,
    CancelResponse, CancelStatus, CreateFlags, CreateMode, DEFAULT_FRAME_VERSION, DrainRequest,
    DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader, HashAlgorithm, HostArch,
    HostProbe, JobCreateRequest, JobId, JobKind, JobLimits, JobRuntime, JobTier, JoinRequest,
    JoinResponse, LeaderTerm, LeaseTerm, MAX_FRAME_PAYLOAD_LEN, MIN_SUPPORTED_PROTOCOL_VERSION,
    MIN_SUPPORTED_RECORD_VERSION, PROTOCOL_VERSION, PlacementEpoch, PlacementKind, PlacementRecord,
    PreemptionOutcome, RECORD_VERSION, ReadyOutcome, RefusalReason, SPAWN_BARE_PROTOCOL_VERSION,
    SPAWN_TENANT_PROTOCOL_VERSION, SnapshotMode, SnapshotParts, SpawnAdmitReply, SpawnBatch,
    SpawnItem, SpawnMode, SpawnReadyEvent, SpawnSource, TerminateRequest, TerminateResponse,
    TerminateStatus, WardenControlMessage, WardenSnapshot, WardenSnapshotCommitted,
    WardenStartColdBoot, WardenStartFromManifest, WardenStatus, WardenTerminate, WireError,
    WorkerMessage, deterministic_cron_firing_id, is_supported_record_version, is_supported_version,
    negotiate_protocol_version,
};

#[test]
fn create_record_fixed_192_bytes_and_flags() {
    assert_eq!(JobCreateRequest::WIRE_LEN, 192);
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
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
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
    };

    let bytes = req.encode().unwrap();
    assert_eq!(bytes.len(), 192);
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
    assert_eq!(rbytes[146], JobRuntime::Rvisor as u8);
    assert_eq!(JobRuntime::Rvisor as u8, 0);
    assert_eq!(JobRuntime::Bare as u8, 1);
    assert_eq!(JobRuntime::Vivid as u8, 2);
    assert_eq!(JobRuntime::default(), JobRuntime::Rvisor);
    assert_eq!(JobRuntime::Rvisor.as_str(), "rvisor");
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
    let mut dirty = rbytes;
    dirty[147] = 1;
    assert_eq!(
        JobCreateRequest::decode(&dirty),
        Err(WireError::NonZeroReserved("create_record.reserved"))
    );
    let mut dirty = rbytes;
    dirty[191] = 1;
    assert_eq!(
        JobCreateRequest::decode(&dirty),
        Err(WireError::NonZeroReserved("create_record.reserved"))
    );
}

#[test]
fn bare_runtime_requires_terminate_preemption_outcome() {
    let base = JobCreateRequest {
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
            rvisor_req.runtime = JobRuntime::Rvisor;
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
        req.runtime = JobRuntime::Rvisor;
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
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind,
        runtime: JobRuntime::Rvisor,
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
            .chain(&bytes[160..192])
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
    for i in [147usize, 151, 168, 191] {
        let mut b = bytes;
        b[i] = 1;
        assert_eq!(
            JobCreateRequest::decode(&b),
            Err(WireError::NonZeroReserved("create_record.reserved"))
        );
    }
}

#[test]
fn v1_records_written_before_the_batch_field_still_decode() {
    // A record from an older build: every byte from 147 on is zero, record version 1.
    let req = compute_request(JobKind::Sandbox, JobTier::Spot, 0);
    let mut old = [0u8; JobCreateRequest::WIRE_LEN];
    old[0..2].copy_from_slice(&1u16.to_le_bytes());
    old[2] = req.blob_tag.0;
    old[3] = 0;
    old[4..8].copy_from_slice(&req.shape_class.to_le_bytes());
    old[8..16].copy_from_slice(&req.tenant_id.to_le_bytes());
    old[16..32].copy_from_slice(&req.request_id);
    old[32..64].copy_from_slice(&req.manifest_digest);
    old[64..96].copy_from_slice(&req.spec_digest);
    old[96..100].copy_from_slice(&req.cpu_millis.to_le_bytes());
    old[100..104].copy_from_slice(&req.memory_mib.to_le_bytes());
    old[104..112].copy_from_slice(&req.deadline_unix_ms.to_le_bytes());
    old[112..116].copy_from_slice(&req.flags.raw().to_le_bytes());
    old[116..120].copy_from_slice(&req.policy_id.to_le_bytes());
    old[120..136].copy_from_slice(&req.affinity_hint.to_le_bytes());
    assert_eq!(RECORD_VERSION, 1);
    assert_eq!(JobCreateRequest::decode(&old).unwrap(), req);
    assert_eq!(req.encode().unwrap(), old);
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
    };
    let e_bytes = e.encode().unwrap();
    assert_eq!(ExitRecord::decode(&e_bytes).unwrap(), e);
}

/// Raising `PROTOCOL_VERSION` must not change a frame built without naming a version: a peer one
/// version behind reads those before, or without, any negotiation.
#[test]
fn default_frames_stay_one_version_behind() {
    assert_eq!(DEFAULT_FRAME_VERSION, PROTOCOL_VERSION - 1);
    let previous_build_reads = |frame: &[u8]| {
        let version = u16::from_le_bytes([frame[4], frame[5]]);
        (MIN_SUPPORTED_PROTOCOL_VERSION..PROTOCOL_VERSION).contains(&version)
    };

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
            .encode_frame_with_version(DEFAULT_FRAME_VERSION, 7)
            .unwrap()
    );
    assert!(previous_build_reads(&frame));
    assert!(!previous_build_reads(
        &terminate
            .encode_frame_with_version(PROTOCOL_VERSION, 7)
            .unwrap()
    ));

    let ready = WardenControlMessage::Ready;
    let frame = ready.encode_frame(7).unwrap();
    assert_eq!(
        frame,
        ready
            .encode_frame_with_version(DEFAULT_FRAME_VERSION, 7)
            .unwrap()
    );
    assert!(previous_build_reads(&frame));
}

#[test]
fn spawn_source_bare_has_its_own_wire_tag() {
    let item = SpawnItem {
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
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 0,
    };
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item],
    });
    let frame = batch.encode_frame_with_version(3, 1).unwrap();
    // Header, two terms, count, request id, job id, attempt, epoch, then the source tag.
    let tag_at = FrameHeader::WIRE_LEN + 8 + 8 + 4 + 16 + 10 + 4 + 8;
    assert_eq!(frame[tag_at], 2);
    assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, batch);

    // The tag exists from version 3: no older frame is built with it or read with it.
    assert_eq!(SPAWN_BARE_PROTOCOL_VERSION, 3);
    assert_eq!(batch.encode_frame(1), Err(WireError::UnsupportedVersion(2)));
    for version in [1, 2] {
        assert_eq!(
            batch.encode_frame_with_version(version, 1),
            Err(WireError::UnsupportedVersion(version))
        );
        let mut older = frame.clone();
        older[4..6].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            WorkerMessage::decode_frame(&older),
            Err(WireError::InvalidDiscriminant {
                field: "spawn_item.source",
                value: 2
            })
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
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 7,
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
fn spawn_item_tenant_is_on_the_wire_from_version_3() {
    let item = SpawnItem {
        request_id: [4; 16],
        job_id: JobId::new(1, 2),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
        mode: SpawnMode::Clone,
        limits: JobLimits::default(),
        deadline_unix_ms: 1,
        tenant_id: 0x0123_4567_89AB_CDEF,
    };
    let batch = |tenant_id| {
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![SpawnItem { tenant_id, ..item }],
        })
    };
    assert_eq!(SPAWN_TENANT_PROTOCOL_VERSION, 3);
    let v3 = batch(item.tenant_id)
        .encode_frame_with_version(3, 1)
        .unwrap();
    let v2 = batch(item.tenant_id)
        .encode_frame_with_version(2, 1)
        .unwrap();
    assert_eq!(v3.len(), v2.len() + 8);
    assert_eq!(&v3[v3.len() - 8..], &item.tenant_id.to_le_bytes());
    assert_eq!(
        WorkerMessage::decode_frame(&v3).unwrap().1,
        batch(item.tenant_id)
    );
    // A version 2 frame has no tenant: it decodes as tenant 0, byte for byte as before.
    assert_eq!(WorkerMessage::decode_frame(&v2).unwrap().1, batch(0));
}

#[test]
fn worker_and_warden_messages_roundtrip() {
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let job_id = JobId::new(2, 100);

    let messages = vec![
        WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: "worker-a".into(),
            listen_addr: "127.0.0.1:41234".into(),
            probe: HostProbe {
                arch: HostArch::Arm64,
                cpu_feature_fingerprint: [0x33; 32],
                total_memory_mib: 16384,
                total_cpu_millis: 8000,
                has_kvm: false,
                reclaimable: true,
                reclaim_notice_ms: 120_000,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 12,
                page_size_bytes: 4096,
                user_va_bits: 48,
                warden_build_digest: [0x44; 32],
                gpu_classes: Vec::new(),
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
                    request_id: [1; 16],
                    job_id,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    source: SpawnSource::ColdBoot {
                        spec: BlobId::new(idx_tag, [0xAA; 32]),
                    },
                    mode: SpawnMode::Clone,
                    limits: JobLimits {
                        cpu_millis: 1000,
                        memory_mib: 256,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 0x0123_4567_89AB_CDEF,
                },
                SpawnItem {
                    request_id: [2; 16],
                    job_id: JobId::new(2, 101),
                    attempt: Attempt(2),
                    epoch: PlacementEpoch(4),
                    source: SpawnSource::Manifest {
                        manifest: BlobId::new(idx_tag, [0xCC; 32]),
                        spec: BlobId::ZERO,
                    },
                    mode: SpawnMode::Resume,
                    limits: JobLimits {
                        cpu_millis: 2000,
                        memory_mib: 1024,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 0,
                },
                SpawnItem {
                    request_id: [3; 16],
                    job_id: JobId::new(2, 102),
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    source: SpawnSource::Bare {
                        spec: BlobId::new(idx_tag, [0xDD; 32]),
                    },
                    mode: SpawnMode::Clone,
                    limits: JobLimits {
                        cpu_millis: 500,
                        memory_mib: 128,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 9,
                },
                SpawnItem {
                    request_id: [4; 16],
                    job_id: JobId::new(2, 103),
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    source: SpawnSource::ImageBuild {
                        spec: BlobId::new(idx_tag, [0xEE; 32]),
                    },
                    mode: SpawnMode::Clone,
                    limits: JobLimits {
                        cpu_millis: 500,
                        memory_mib: 128,
                    },
                    deadline_unix_ms: 1_900_000_000_000,
                    tenant_id: 9,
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
        WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
        WardenControlMessage::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION,
        },
        WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id,
            worker_id: 77,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: BlobId::new(idx_tag, [0xAA; 32]),
            lease_deadline_ms: 12_000,
        }),
        WardenControlMessage::Ready,
        WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 }),
        WardenControlMessage::QueryStatus,
        WardenControlMessage::Status(WardenStatus::Running),
        WardenControlMessage::Exited(ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id: 77,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1_900_000_010_000,
        }),
        WardenControlMessage::Error {
            code: -1,
            message: "failed".into(),
        },
    ];
    for (i, msg) in warden_msgs.iter().enumerate() {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, 100 + i as u64)
            .unwrap();
        let (hdr, decoded) = WardenControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, 100 + i as u64);
        assert_eq!(&decoded, msg);
        let decoded_payload = WardenControlMessage::decode_payload(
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
        negotiate_protocol_version(MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION),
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
        WardenControlMessage::Ready.encode_frame_with_version(PROTOCOL_VERSION + 1, 1),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );
    assert_eq!(
        WorkerMessage::decode_payload(PROTOCOL_VERSION + 1, 2, &[]),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );
    assert_eq!(
        WardenControlMessage::decode_payload(PROTOCOL_VERSION + 1, 102, &[]),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );

    // Data-class blob tag rejected on JobCreateRequest with non-zero digests.
    let bad_tag_req = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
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
    };
    assert!(matches!(
        bad_tag_req.encode(),
        Err(WireError::InvalidField(_))
    ));
}

#[test]
fn protocol_v2_messages_round_trip_and_v1_rejects_v2_only_messages() {
    use rvisor_protocol::{
        LeaseRenewRequest, LeaseRenewResponse, ShardWatermark, SnapshotRequest, SnapshotResponse,
        SnapshotStatus, TelemetryBatch,
    };

    assert_eq!(PROTOCOL_VERSION, 3);
    assert_eq!(MIN_SUPPORTED_PROTOCOL_VERSION, 1);
    assert_eq!(negotiate_protocol_version(1, 3), Some(3));
    assert_eq!(negotiate_protocol_version(1, 1), Some(1));
    assert_eq!(negotiate_protocol_version(1, 2), Some(2));
    assert_eq!(negotiate_protocol_version(2, 2), Some(2));

    let v2_worker_msgs = [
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
        }),
        WorkerMessage::SnapshotResponse(SnapshotResponse {
            job_id: JobId::new(2, 99),
            epoch: PlacementEpoch(4),
            status: SnapshotStatus::StaleTerm,
            captured_parts: SnapshotParts::NONE,
            manifest: BlobId::default(),
            dirty_bytes: 0,
            message: "stale lease".into(),
        }),
    ];

    for (i, msg) in v2_worker_msgs.iter().enumerate() {
        // v2 round-trip succeeds.
        let frame = msg
            .encode_frame_with_version(2, 500 + i as u64)
            .expect("encode v2 worker message");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode v2 worker message");
        assert_eq!(hdr.version, 2);
        assert_eq!(hdr.correlation_id, 500 + i as u64);
        assert_eq!(&decoded, msg);

        // Encoding with v1 is rejected cleanly.
        assert_eq!(
            msg.encode_frame_with_version(1, 500 + i as u64),
            Err(WireError::UnsupportedVersion(1))
        );
        // Decoding a v2 msg_type tagged with header version 1 is rejected cleanly.
        assert_eq!(
            WorkerMessage::decode_payload(1, hdr.msg_type, &frame[FrameHeader::WIRE_LEN..]),
            Err(WireError::UnsupportedVersion(1))
        );
    }

    // WardenControlMessage v2-only messages round-trip and are rejected at v1.
    let manifest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x6D; 32],
    );
    for (i, msg) in [
        WardenControlMessage::RenewLease {
            lease_deadline_ms: 45_000,
        },
        WardenControlMessage::RenewLeaseAck,
        WardenControlMessage::StartFromManifest(WardenStartFromManifest {
            job_id: JobId::new(4, 9),
            worker_id: 77,
            attempt: Attempt(2),
            epoch: PlacementEpoch(5),
            manifest,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Clone,
            lease_deadline_ms: 12_000,
        }),
        WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(5),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        WardenControlMessage::SnapshotCommitted(WardenSnapshotCommitted {
            manifest,
            captured_parts: SnapshotParts::FS_AND_MEMORY,
            bytes_written: 1 << 20,
        }),
    ]
    .iter()
    .enumerate()
    {
        let frame = msg
            .encode_frame_with_version(2, 900 + i as u64)
            .expect("encode v2 warden message");
        let (hdr, decoded) =
            WardenControlMessage::decode_frame(&frame).expect("decode v2 warden message");
        assert_eq!(hdr.version, 2);
        assert_eq!(&decoded, msg);
        assert_eq!(
            msg.encode_frame_with_version(1, 900 + i as u64),
            Err(WireError::UnsupportedVersion(1))
        );
        assert_eq!(
            WardenControlMessage::decode_payload(1, hdr.msg_type, &frame[FrameHeader::WIRE_LEN..]),
            Err(WireError::UnsupportedVersion(1))
        );
    }

    assert_eq!(
        WardenControlMessage::SnapshotCommitted(WardenSnapshotCommitted {
            manifest,
            captured_parts: SnapshotParts::NONE,
            bytes_written: 0,
        })
        .encode_frame(1),
        Err(WireError::InvalidField(
            "warden_snapshot_committed.captured_parts"
        ))
    );
    let start = WardenControlMessage::StartFromManifest(WardenStartFromManifest {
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
        WardenControlMessage::decode_frame(&bad_mode),
        Err(WireError::InvalidDiscriminant {
            field: "warden_start_from_manifest.mode",
            value: 7,
        })
    );

    // Wire v1 messages continue to round-trip identically under version 1 (N - 1).
    let v1_ready = WardenControlMessage::Ready
        .encode_frame_with_version(1, 77)
        .expect("encode v1 Ready");
    let (hdr, decoded) = WardenControlMessage::decode_frame(&v1_ready).expect("decode v1 Ready");
    assert_eq!(hdr.version, 1);
    assert_eq!(decoded, WardenControlMessage::Ready);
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
            .encode_frame_with_version(2, 100)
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
        });
        let resp_frame = resp
            .encode_frame_with_version(2, 101)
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
    .encode_frame_with_version(2, 200)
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
    })
    .encode_frame_with_version(2, 201)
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
            bad_req.encode_frame_with_version(2, 202),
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
        });
        assert_eq!(
            bad_resp.encode_frame_with_version(2, 203),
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
        });
        let mut frame = ok_resp
            .encode_frame_with_version(2, 300)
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
        });
        assert_eq!(
            bad_non_empty.encode_frame_with_version(2, 301),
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
        });
        assert_eq!(
            bad_reserved.encode_frame_with_version(2, 302),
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
        let frame = msg.encode_frame_with_version(3, i as u64).unwrap();
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, i as u64);
        assert_eq!(&decoded, msg);
    }
    let tags: Vec<u16> = messages[..4]
        .iter()
        .map(|m| {
            FrameHeader::decode(&m.encode_frame_with_version(3, 0).unwrap())
                .unwrap()
                .msg_type
        })
        .collect();
    assert_eq!(tags, [19, 20, 21, 22]);

    for (i, msg) in messages.iter().enumerate() {
        assert_eq!(
            msg.encode_frame(i as u64),
            Err(WireError::UnsupportedVersion(2)),
            "console messages exist only from version 3"
        );
    }
    let mut old = messages[0].encode_frame_with_version(3, 0).unwrap();
    old[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        WorkerMessage::decode_frame(&old),
        Err(WireError::InvalidDiscriminant {
            field: "frame_header.msg_type",
            value: 19
        })
    ));

    let mut bad = messages[1].encode_frame_with_version(3, 0).unwrap();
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
    let frame = attach.encode_frame_with_version(3, 1).unwrap();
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
    let msg = WardenControlMessage::ConsoleResize {
        rows: 42,
        cols: 132,
    };

    // Round-trips cleanly at CONSOLE_PROTOCOL_VERSION (v3) with exact 4-byte LE payload.
    let frame = msg
        .encode_frame_with_version(rvisor_protocol::CONSOLE_PROTOCOL_VERSION, 777)
        .expect("encode ConsoleResize at v3");
    let (hdr, decoded) = WardenControlMessage::decode_frame(&frame).expect("decode ConsoleResize");
    assert_eq!(hdr.version, rvisor_protocol::CONSOLE_PROTOCOL_VERSION);
    assert_eq!(hdr.msg_type, 114);
    assert_eq!(hdr.payload_len, 4);
    assert_eq!(hdr.correlation_id, 777);
    assert_eq!(decoded, msg);
    assert_eq!(
        &frame[FrameHeader::WIRE_LEN..],
        &[42u16.to_le_bytes(), 132u16.to_le_bytes()].concat()
    );

    // Rejected on encode and decode at v1 and v2 (and via default v2 encode_frame).
    for old in [1u16, 2u16] {
        assert_eq!(
            msg.encode_frame_with_version(old, 1),
            Err(WireError::UnsupportedVersion(old))
        );
        assert_eq!(
            WardenControlMessage::decode_payload(old, 114, &frame[FrameHeader::WIRE_LEN..]),
            Err(WireError::UnsupportedVersion(old))
        );
    }
    assert_eq!(
        msg.encode_frame(1),
        Err(WireError::UnsupportedVersion(
            rvisor_protocol::DEFAULT_FRAME_VERSION
        ))
    );

    // Truncated and oversized payloads are rejected.
    assert_eq!(
        WardenControlMessage::decode_payload(
            rvisor_protocol::CONSOLE_PROTOCOL_VERSION,
            114,
            &[24, 0]
        ),
        Err(WireError::BufferTooShort {
            expected: 4,
            actual: 2,
        })
    );
    assert_eq!(
        WardenControlMessage::decode_payload(
            rvisor_protocol::CONSOLE_PROTOCOL_VERSION,
            114,
            &[24, 0, 80, 0, 99]
        ),
        Err(WireError::TrailingBytes(1))
    );
}

#[test]
fn warden_guest_ready_roundtrip_and_version_gating() {
    let msg = WardenControlMessage::GuestReady;

    for version in [DEFAULT_FRAME_VERSION, PROTOCOL_VERSION] {
        let frame = msg
            .encode_frame_with_version(version, 0)
            .expect("encode GuestReady");
        assert_eq!(frame.len(), FrameHeader::WIRE_LEN);
        let (hdr, decoded) = WardenControlMessage::decode_frame(&frame).expect("decode GuestReady");
        assert_eq!(hdr.version, version);
        assert_eq!(hdr.msg_type, 117);
        assert_eq!(hdr.payload_len, 0);
        assert_eq!(hdr.correlation_id, 0);
        assert_eq!(decoded, msg);
        assert_eq!(
            WardenControlMessage::decode_payload(version, 117, &[]),
            Ok(WardenControlMessage::GuestReady)
        );
    }

    let default_frame = msg.encode_frame(0).expect("default encode GuestReady");
    assert_eq!(
        default_frame,
        msg.encode_frame_with_version(DEFAULT_FRAME_VERSION, 0)
            .unwrap()
    );

    // Rejected on encode and decode at v1 and unsupported versions.
    for bad in [0u16, 1, PROTOCOL_VERSION + 1] {
        assert_eq!(
            msg.encode_frame_with_version(bad, 0),
            Err(WireError::UnsupportedVersion(bad))
        );
        assert_eq!(
            WardenControlMessage::decode_payload(bad, 117, &[]),
            Err(WireError::UnsupportedVersion(bad))
        );
    }

    // Any non-empty payload is rejected as trailing bytes.
    assert_eq!(
        WardenControlMessage::decode_payload(DEFAULT_FRAME_VERSION, 117, &[1]),
        Err(WireError::TrailingBytes(1))
    );
    assert_eq!(
        WardenControlMessage::decode_payload(PROTOCOL_VERSION, 117, &[1, 2]),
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

    // Reserved bits 4..=7 and 20..=31 must still be rejected on validate(), encode(), and decode().
    let valid_wire = compute_request(JobKind::Sandbox, JobTier::OnDemand, 0)
        .encode()
        .unwrap();
    for bit in (4u32..=7).chain(20u32..=31) {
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
