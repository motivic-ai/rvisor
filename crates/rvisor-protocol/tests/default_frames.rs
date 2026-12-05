#![forbid(unsafe_code)]

//! Default frames are framed at protocol version 7 (`PROTOCOL_VERSION == PROTOCOL_VERSION == 7`)
//! and match `golden/default_frames_v7.txt` byte for byte; versions 1 through 6 are refused at
//! header decode before any payload is touched.

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelResponse,
    CancelStatus, DrainRequest, DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JobId, JobLimits, JobRuntime, JoinRequest, JoinResponse,
    LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    RECORD_VERSION, ReadyOutcome, RefusalReason, RuntimeControlMessage, RuntimeSnapshot,
    RuntimeSnapshotCommitted, RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeStatus,
    RuntimeTerminate, ShardWatermark, SnapshotMode, SnapshotParts, SnapshotRequest,
    SnapshotResponse, SnapshotStatus, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnMode,
    SpawnReadyEvent, SpawnSource, TelemetryBatch, TerminateRequest, TerminateResponse,
    TerminateStatus, WireError, WorkerMessage, is_supported_version, negotiate_protocol_version,
};

const GOLDEN: &str = include_str!("golden/default_frames_v7.txt");

fn join() -> JoinRequest {
    JoinRequest {
        min_protocol_version: 1,
        max_protocol_version: 2,
        identity: "worker-a".into(),
        listen_addr: "127.0.0.1:41234".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x33; 32],
            total_memory_mib: 16384,
            total_cpu_millis: 8000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: true,
            reclaim_notice_ms: 120_000,
            gpu_count: 2,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x44; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    }
}

fn exit_record() -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(2, 100),
        reason: ExitReason::Exited,
        worker_id: 77,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 3,
        exited_at_unix_ms: 1_900_000_010_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

fn worker_samples() -> Vec<(&'static str, WorkerMessage)> {
    let index = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let job_id = JobId::new(2, 100);
    vec![
        ("join_request", WorkerMessage::JoinRequest(join())),
        (
            "join_response",
            WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: 2,
                worker_id: 77,
                lease_term: LeaseTerm(5),
                lease_duration_ms: 15_000,
                fence_margin_ms: 3_000,
                tunnel_key: [0x55; 32],
                telemetry_interval_ms: 500,
            }),
        ),
        (
            "spawn_batch",
            WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(5),
                items: vec![
                    SpawnItem {
                        gpu_count: 2,
                        gpu_kind: rvisor_protocol::GpuKind::new("L40s").unwrap(),
                        request_id: [1; 16],
                        job_id,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        source: SpawnSource::ColdBoot {
                            spec: BlobId::new(index, [0xAA; 32]),
                        },
                        mode: SpawnMode::Clone,
                        runtime: JobRuntime::Warden,
                        limits: JobLimits {
                            cpu_millis: 1000,
                            memory_mib: 256,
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
                        request_id: [2; 16],
                        job_id: JobId::new(2, 101),
                        attempt: Attempt(2),
                        epoch: PlacementEpoch(4),
                        source: SpawnSource::Manifest {
                            manifest: BlobId::new(index, [0xCC; 32]),
                            spec: BlobId::ZERO,
                        },
                        mode: SpawnMode::Resume,
                        runtime: JobRuntime::Warden,
                        limits: JobLimits {
                            cpu_millis: 2000,
                            memory_mib: 1024,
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
        ),
        (
            "spawn_admit_reply",
            WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: [2; 16],
                job_id,
                attempt: Attempt(2),
                decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
            }),
        ),
        (
            "spawn_ready_event",
            WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                request_id: [1; 16],
                job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                outcome: ReadyOutcome::Failed {
                    code: -2,
                    message: "missing blob".into(),
                },
            }),
        ),
        (
            "cancel_request",
            WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(5),
                request_id: [1; 16],
                attempt: Attempt(1),
                deadline_unix_ms: 1_900_000_000_000,
            }),
        ),
        (
            "cancel_response",
            WorkerMessage::CancelResponse(CancelResponse {
                request_id: [1; 16],
                attempt: Attempt(1),
                status: CancelStatus::Running,
            }),
        ),
        (
            "terminate_request",
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(5),
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: 5000,
            }),
        ),
        (
            "terminate_response",
            WorkerMessage::TerminateResponse(TerminateResponse {
                job_id,
                status: TerminateStatus::Delivered,
            }),
        ),
        (
            "drain_request",
            WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(5),
                deadline_ms: 90_000,
            }),
        ),
        (
            "drain_response",
            WorkerMessage::DrainResponse(DrainResponse {
                worker_id: 77,
                active_jobs: 3,
                pending_exits: 1,
                accepted: true,
            }),
        ),
        (
            "exit_report",
            WorkerMessage::ExitReport(ExitReport {
                lease_term: LeaseTerm(5),
                record: exit_record(),
                result: BlobId::ZERO,
            }),
        ),
        (
            "exit_ack",
            WorkerMessage::ExitAck {
                job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
        ),
        (
            "telemetry_batch",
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
                watermarks: vec![ShardWatermark {
                    shard_id: 7,
                    last_applied_sequence: 55_432,
                }],
                job_activity: Vec::new(),
            }),
        ),
        (
            "lease_renew_request",
            WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: 42,
                current_lease_term: LeaseTerm(7),
                draining: true,
                drain_until_ms: 9_000,
            }),
        ),
        (
            "lease_renew_response",
            WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 42,
                lease_term: LeaseTerm(8),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                accepted: true,
            }),
        ),
        (
            "snapshot_request",
            WorkerMessage::SnapshotRequest(SnapshotRequest {
                leader_term: LeaderTerm(11),
                lease_term: LeaseTerm(8),
                job_id,
                epoch: PlacementEpoch(4),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        ),
        (
            "snapshot_response",
            WorkerMessage::SnapshotResponse(SnapshotResponse {
                job_id,
                epoch: PlacementEpoch(4),
                status: SnapshotStatus::Committed,
                captured_parts: SnapshotParts::FS_AND_MEMORY,
                manifest: BlobId::new(index, [0x5A; 32]),
                dirty_bytes: 16 * 1024 * 1024,
                message: "ok".into(),
                vivid_cpu_tag: None,
                vivid_machine_view_digest: [0; 32],
            }),
        ),
    ]
}

fn warden_samples() -> Vec<(&'static str, RuntimeControlMessage)> {
    let index = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    vec![
        (
            "warden_hello",
            RuntimeControlMessage::Hello {
                min_protocol_version: 1,
                max_protocol_version: 2,
            },
        ),
        (
            "warden_start_cold_boot",
            RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(2, 100),
                worker_id: 77,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::new(index, [0xAA; 32]),
                lease_deadline_ms: 12_000,
            }),
        ),
        ("warden_ready", RuntimeControlMessage::Ready),
        (
            "warden_terminate",
            RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 5_000 }),
        ),
        ("warden_query_status", RuntimeControlMessage::QueryStatus),
        (
            "warden_status",
            RuntimeControlMessage::Status(RuntimeStatus::Running),
        ),
        (
            "warden_exited",
            RuntimeControlMessage::Exited(exit_record()),
        ),
        (
            "warden_error",
            RuntimeControlMessage::Error {
                code: -5,
                message: "boom".into(),
            },
        ),
        (
            "warden_hello_ack",
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: 2,
            },
        ),
        (
            "warden_renew_lease",
            RuntimeControlMessage::RenewLease {
                lease_deadline_ms: 30_000,
            },
        ),
        (
            "warden_renew_lease_ack",
            RuntimeControlMessage::RenewLeaseAck,
        ),
        (
            "warden_start_from_manifest",
            RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
                job_id: JobId::new(2, 101),
                worker_id: 77,
                attempt: Attempt(2),
                epoch: PlacementEpoch(4),
                manifest: BlobId::new(index, [0xCC; 32]),
                spec_blob: BlobId::new(index, [0xAA; 32]),
                mode: SpawnMode::Clone,
                lease_deadline_ms: 12_000,
            }),
        ),
        (
            "warden_snapshot",
            RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(4),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        ),
        (
            "warden_snapshot_committed",
            RuntimeControlMessage::SnapshotCommitted(RuntimeSnapshotCommitted {
                manifest: BlobId::new(index, [0x5A; 32]),
                captured_parts: SnapshotParts::FS_AND_MEMORY,
                bytes_written: 16 * 1024 * 1024,
            }),
        ),
    ]
}

/// One `name hex` line per sample, each framed by the default path.
fn lines() -> Vec<String> {
    let hex = |frame: Vec<u8>| frame.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let worker = worker_samples()
        .into_iter()
        .map(|(name, msg)| (name, msg.encode_frame(7).unwrap()));
    let warden = warden_samples()
        .into_iter()
        .map(|(name, msg)| (name, msg.encode_frame(7).unwrap()));
    worker
        .chain(warden)
        .map(|(name, frame)| format!("{name} {}", hex(frame)))
        .collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn default_frames_are_v7_and_byte_identical_to_the_golden_file() {
    let golden: Vec<&str> = GOLDEN.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(lines(), golden);

    let mut msg_types = Vec::new();
    for line in &golden {
        let frame = unhex(line.split_once(' ').unwrap().1);
        let header = FrameHeader::decode(&frame).unwrap();
        assert_eq!(header.version, PROTOCOL_VERSION, "{line}");
        msg_types.push(header.msg_type);
    }
    let every_type: Vec<u16> = (1..=18).chain(100..=113).collect();
    msg_types.sort_unstable();
    assert_eq!(msg_types, every_type);
}

#[test]
fn older_versions_1_to_6_are_refused_for_every_golden_frame() {
    assert_eq!(PROTOCOL_VERSION, 7);
    assert_eq!(negotiate_protocol_version(1, 6), None);
    assert_eq!(negotiate_protocol_version(5, 5), None);
    assert_eq!(negotiate_protocol_version(1, 7), Some(7));
    assert_eq!(negotiate_protocol_version(7, 7), Some(7));

    for old_ver in 1u16..=6 {
        let err = WireError::UnsupportedVersion(old_ver);
        for (name, msg) in worker_samples() {
            assert_eq!(
                msg.encode_frame_with_version(old_ver, 7),
                Err(err.clone()),
                "{name} v{old_ver}"
            );
        }
        for (name, msg) in warden_samples() {
            assert_eq!(
                msg.encode_frame_with_version(old_ver, 7),
                Err(err.clone()),
                "{name} v{old_ver}"
            );
        }
        for line in GOLDEN.lines().filter(|l| !l.starts_with('#')) {
            let (name, hex) = line.split_once(' ').unwrap();
            let mut frame = unhex(hex);
            frame[4..6].copy_from_slice(&old_ver.to_le_bytes());
            let payload = &frame[FrameHeader::WIRE_LEN..];
            let msg_type = u16::from_le_bytes([frame[6], frame[7]]);
            assert_eq!(
                FrameHeader::decode(&frame),
                Err(err.clone()),
                "{name} v{old_ver}"
            );
            if name.starts_with("warden_") {
                assert_eq!(
                    RuntimeControlMessage::decode_payload(old_ver, msg_type, payload),
                    Err(err.clone()),
                    "{name} v{old_ver}"
                );
            } else {
                assert_eq!(
                    WorkerMessage::decode_payload(old_ver, msg_type, payload),
                    Err(err.clone()),
                    "{name} v{old_ver}"
                );
            }
        }
    }
}

/// `FrameHeader::decode` accepts only `PROTOCOL_VERSION` (7) for both worker and warden frames
/// and refuses every other version before touching payload bytes.
#[test]
fn frame_header_accepts_only_protocol_version_7() {
    for version in 0..=PROTOCOL_VERSION + 1 {
        for msg_type in 0..=u16::MAX {
            let header = FrameHeader {
                version,
                msg_type,
                payload_len: 64,
                correlation_id: 7,
            }
            .encode();
            let at = format!("({version}, {msg_type})");
            let refused = Some(WireError::UnsupportedVersion(version));
            let supported = is_supported_version(version);

            assert_eq!(FrameHeader::decode(&header).is_ok(), supported, "{at}");
            if !supported {
                assert_eq!(FrameHeader::decode(&header).err(), refused, "{at}");
                assert_eq!(
                    RuntimeControlMessage::decode_frame(&header).err(),
                    refused,
                    "{at}"
                );
                assert_eq!(WorkerMessage::decode_frame(&header).err(), refused, "{at}");
            }
        }
    }
}

/// Regression test for #1456: a Hello frame whose header carries an older version (e.g. v5
/// advertising range 4..=6 or even a range containing PROTOCOL_VERSION) is rejected at header
/// decode before dispatch, and `negotiate_protocol_version` accepts only ranges containing
/// `PROTOCOL_VERSION`.
#[test]
fn hello_frame_with_non_current_header_version_is_rejected_before_dispatch() {
    assert_eq!(negotiate_protocol_version(4, 6), None);
    assert_eq!(
        negotiate_protocol_version(PROTOCOL_VERSION - 1, PROTOCOL_VERSION - 1),
        None
    );
    assert_eq!(
        negotiate_protocol_version(PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 2),
        None
    );
    assert_eq!(
        negotiate_protocol_version(PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1),
        Some(PROTOCOL_VERSION)
    );
    assert_eq!(
        negotiate_protocol_version(PROTOCOL_VERSION, PROTOCOL_VERSION),
        Some(PROTOCOL_VERSION)
    );

    for (min_v, max_v) in [(4u16, 6u16), (4, PROTOCOL_VERSION + 1)] {
        let mut frame = RuntimeControlMessage::Hello {
            min_protocol_version: min_v,
            max_protocol_version: max_v,
        }
        .encode_frame(42)
        .unwrap();
        for bad_hdr_ver in [5u16, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            frame[4..6].copy_from_slice(&bad_hdr_ver.to_le_bytes());
            assert_eq!(
                FrameHeader::decode(&frame),
                Err(WireError::UnsupportedVersion(bad_hdr_ver))
            );
            assert_eq!(
                RuntimeControlMessage::decode_frame(&frame),
                Err(WireError::UnsupportedVersion(bad_hdr_ver))
            );
        }
    }
}
