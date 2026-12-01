#![forbid(unsafe_code)]

//! Frames built without naming a version stay at v2 and keep the bytes they had before
//! `JOIN_GPU_CLASSES_VERSION` existed, so a build that knows nothing newer than v2 still reads
//! them. The one frame such a build refuses is a `JoinRequest` its sender framed at
//! `JOIN_GPU_CLASSES_VERSION`.
//!
//! `golden/default_frames_v2.txt` holds what the commit named in its first line emitted for
//! the samples below; `lines()` is what this build emits.

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelResponse,
    CancelStatus, DrainRequest, DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JOIN_GPU_CLASSES_VERSION, JobId, JobLimits, JoinRequest,
    JoinResponse, LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, PlacementEpoch,
    RECORD_VERSION, ReadyOutcome, RefusalReason, ShardWatermark, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotResponse, SnapshotStatus, SpawnAdmitReply, SpawnBatch, SpawnItem,
    SpawnMode, SpawnReadyEvent, SpawnSource, TelemetryBatch, TerminateRequest, TerminateResponse,
    TerminateStatus, WardenControlMessage, WardenSnapshot, WardenSnapshotCommitted,
    WardenStartColdBoot, WardenStartFromManifest, WardenStatus, WardenTerminate, WireError,
    WorkerMessage,
};

const GOLDEN: &str = include_str!("golden/default_frames_v2.txt");
const V: u16 = JOIN_GPU_CLASSES_VERSION;

fn join() -> JoinRequest {
    JoinRequest {
        min_protocol_version: 1,
        max_protocol_version: 2,
        identity: "worker-a".into(),
        listen_addr: "127.0.0.1:41234".into(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x33; 32],
            total_memory_mib: 16384,
            total_cpu_millis: 8000,
            has_kvm: true,
            reclaimable: true,
            reclaim_notice_ms: 120_000,
            gpu_count: 2,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x44; 32],
            gpu_classes: Vec::new(),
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
                        request_id: [1; 16],
                        job_id,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        source: SpawnSource::ColdBoot {
                            spec: BlobId::new(index, [0xAA; 32]),
                        },
                        mode: SpawnMode::Clone,
                        limits: JobLimits {
                            cpu_millis: 1000,
                            memory_mib: 256,
                        },
                        deadline_unix_ms: 1_900_000_000_000,
                        tenant_id: 9,
                    },
                    SpawnItem {
                        request_id: [2; 16],
                        job_id: JobId::new(2, 101),
                        attempt: Attempt(2),
                        epoch: PlacementEpoch(4),
                        source: SpawnSource::Manifest {
                            manifest: BlobId::new(index, [0xCC; 32]),
                            spec: BlobId::ZERO,
                        },
                        mode: SpawnMode::Resume,
                        limits: JobLimits {
                            cpu_millis: 2000,
                            memory_mib: 1024,
                        },
                        deadline_unix_ms: 1_900_000_000_000,
                        tenant_id: 9,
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
            }),
        ),
    ]
}

fn warden_samples() -> Vec<(&'static str, WardenControlMessage)> {
    let index = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    vec![
        (
            "warden_hello",
            WardenControlMessage::Hello {
                min_protocol_version: 1,
                max_protocol_version: 2,
            },
        ),
        (
            "warden_start_cold_boot",
            WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(2, 100),
                worker_id: 77,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::new(index, [0xAA; 32]),
                lease_deadline_ms: 12_000,
            }),
        ),
        ("warden_ready", WardenControlMessage::Ready),
        (
            "warden_terminate",
            WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 }),
        ),
        ("warden_query_status", WardenControlMessage::QueryStatus),
        (
            "warden_status",
            WardenControlMessage::Status(WardenStatus::Running),
        ),
        ("warden_exited", WardenControlMessage::Exited(exit_record())),
        (
            "warden_error",
            WardenControlMessage::Error {
                code: -5,
                message: "boom".into(),
            },
        ),
        (
            "warden_hello_ack",
            WardenControlMessage::HelloAck {
                negotiated_protocol_version: 2,
            },
        ),
        (
            "warden_renew_lease",
            WardenControlMessage::RenewLease {
                lease_deadline_ms: 30_000,
            },
        ),
        (
            "warden_renew_lease_ack",
            WardenControlMessage::RenewLeaseAck,
        ),
        (
            "warden_start_from_manifest",
            WardenControlMessage::StartFromManifest(WardenStartFromManifest {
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
            WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(4),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        ),
        (
            "warden_snapshot_committed",
            WardenControlMessage::SnapshotCommitted(WardenSnapshotCommitted {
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

/// A build whose newest version is 2: it refuses any other frame header before the payload.
fn v2_build_decode(frame: &[u8]) -> Result<WorkerMessage, WireError> {
    let version = u16::from_le_bytes([frame[4], frame[5]]);
    if !(1..=2).contains(&version) {
        return Err(WireError::UnsupportedVersion(version));
    }
    WorkerMessage::decode_frame(frame).map(|(_, msg)| msg)
}

#[test]
fn default_frames_are_v2_and_byte_identical_to_the_golden_file() {
    let golden: Vec<&str> = GOLDEN.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(lines(), golden);

    let mut msg_types = Vec::new();
    for line in &golden {
        let frame = unhex(line.split_once(' ').unwrap().1);
        let header = FrameHeader::decode(&frame).unwrap();
        assert_eq!(header.version, 2, "{line}");
        msg_types.push(header.msg_type);
    }
    let every_type: Vec<u16> = (1..=18).chain(100..=113).collect();
    msg_types.sort_unstable();
    assert_eq!(msg_types, every_type);
}

#[test]
fn a_v2_build_reads_a_default_join_and_refuses_a_join_with_classes() {
    let msg = WorkerMessage::JoinRequest(join());
    let default = msg.encode_frame(7).unwrap();
    assert_eq!(v2_build_decode(&default).unwrap(), msg);
    assert_eq!(default, msg.encode_frame_with_version(2, 7).unwrap());

    let listed = msg.encode_frame_with_version(V, 7).unwrap();
    assert_eq!(
        v2_build_decode(&listed),
        Err(WireError::UnsupportedVersion(V))
    );
    assert_eq!(WorkerMessage::decode_frame(&listed).unwrap().1, msg);
}

#[test]
fn the_class_list_version_exists_for_the_join_alone_and_no_session_negotiates_it() {
    use rvisor_protocol::{PROTOCOL_VERSION, is_supported_version, negotiate_protocol_version};
    assert!(V > PROTOCOL_VERSION && !is_supported_version(V));
    assert_eq!(negotiate_protocol_version(1, V), Some(PROTOCOL_VERSION));
    assert_eq!(negotiate_protocol_version(V, V), None);

    let refused = Err(WireError::UnsupportedVersion(V));
    for (name, msg) in worker_samples().into_iter().skip(1) {
        assert_eq!(msg.encode_frame_with_version(V, 7), refused, "{name}");
    }
    for (name, msg) in warden_samples() {
        assert_eq!(msg.encode_frame_with_version(V, 7), refused, "{name}");
    }

    // Relabelled, every frame fails the session header; only the join passes the worker header.
    for line in GOLDEN.lines().filter(|l| !l.starts_with('#')) {
        let (name, hex) = line.split_once(' ').unwrap();
        let mut frame = unhex(hex);
        frame[4] = V as u8;
        let payload = &frame[FrameHeader::WIRE_LEN..];
        let msg_type = u16::from_le_bytes([frame[6], frame[7]]);
        let session = FrameHeader::decode(&frame);
        assert_eq!(session, Err(WireError::UnsupportedVersion(V)), "{name}");
        let header = FrameHeader::decode_worker(&frame);
        if name == "join_request" {
            assert_eq!(header.unwrap().version, V);
            continue;
        }
        assert_eq!(header, Err(WireError::UnsupportedVersion(V)), "{name}");
        if name.starts_with("warden_") {
            let got = WardenControlMessage::decode_payload(V, msg_type, payload);
            assert_eq!(got, Err(WireError::UnsupportedVersion(V)), "{name}");
        } else {
            let got = WorkerMessage::decode_payload(V, msg_type, payload);
            assert_eq!(got, Err(WireError::UnsupportedVersion(V)), "{name}");
        }
    }
}

/// `FrameHeader::decode` refuses any header above `PROTOCOL_VERSION` before the payload;
/// `decode_worker` additionally lets a join at `JOIN_GPU_CLASSES_VERSION` and worker exec
/// messages at `EXEC_PROTOCOL_VERSION` through, and `decode_warden` lets warden exec messages
/// at `EXEC_PROTOCOL_VERSION` through.
#[test]
fn only_the_worker_header_reads_a_join_at_the_class_list_version() {
    use rvisor_protocol::{EXEC_PROTOCOL_VERSION, is_supported_version};
    let max_v = V.max(EXEC_PROTOCOL_VERSION);
    for version in 0..=max_v + 1 {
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
            let session = is_supported_version(version);
            let worker = session
                || (version == V && msg_type == 1)
                || (version == EXEC_PROTOCOL_VERSION && matches!(msg_type, 25 | 26));
            let warden =
                session || (version == EXEC_PROTOCOL_VERSION && matches!(msg_type, 115 | 116));

            assert_eq!(FrameHeader::decode(&header).is_ok(), session, "{at}");
            assert_eq!(FrameHeader::decode_worker(&header).is_ok(), worker, "{at}");
            assert_eq!(FrameHeader::decode_warden(&header).is_ok(), warden, "{at}");
            if !session {
                assert_eq!(FrameHeader::decode(&header).err(), refused, "{at}");
            }
            if !warden {
                let got = WardenControlMessage::decode_frame(&header).err();
                assert_eq!(got, refused, "{at}");
            }
            if !worker {
                let got = WorkerMessage::decode_frame(&header).err();
                assert_eq!(got, refused, "{at}");
            }
        }
    }
}
