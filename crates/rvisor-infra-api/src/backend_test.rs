use super::*;

#[test]
fn embedded_worker_listing_rejects_another_shard() {
    let log = SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(3, LeaderTerm(1)));
    for config in [
        ApiBackend::EmbeddedLog(log.clone()),
        ApiBackend::EmbeddedMultiShard(vec![(2, log.clone())]),
    ] {
        let backend = LogBackend::from_config(config, Duration::from_secs(1)).unwrap();
        let err = backend.list_workers_for_shard(2).unwrap_err();
        assert_eq!(err.message, "log serves shard 3, not shard 2");
    }
}

/// Each write the backend wraps reaches the timer under its own name. The timer here reports
/// every call that takes any time at all, and a call is repeated until its line shows.
#[test]
fn every_wrapped_write_is_timed_under_its_name() {
    use std::sync::Arc;

    use rvisor_infra_log::{ShardLog, SlowWriteGate};
    use rvisor_protocol::{
        AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason,
        HashAlgorithm, JobKind, JobRuntime, JobTier, PlacementEpoch, PreemptionOutcome,
        RECORD_VERSION,
    };

    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&lines);
    let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut backend =
        LogBackend::from_config(ApiBackend::EmbeddedLog(shared), Duration::from_secs(1)).unwrap();
    // The timer the backend built, made to report every call.
    assert_eq!(backend.slow.bound(), Duration::from_millis(250));
    backend.slow = backend
        .slow
        .with_gate(SlowWriteGate::with_interval(Duration::ZERO, Duration::ZERO))
        .with_sink(Arc::new(move |line: &str| {
            sink_lines.lock().unwrap().push(line.to_owned())
        }));
    let job_id = JobId::new(0, 1);
    let calls: [(&str, &dyn Fn()); 4] = [
        ("append_create", &|| {
            let request = JobCreateRequest {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                record_version: RECORD_VERSION,
                blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                kind: JobKind::Sandbox,
                runtime: JobRuntime::Rvisor,
                shape_class: 0,
                tenant_id: 1,
                request_id: [1; 16],
                manifest_digest: [0; 32],
                spec_digest: [0xaa; 32],
                cpu_millis: 1000,
                memory_mib: 512,
                deadline_unix_ms: u64::MAX,
                flags: CreateFlags::new(
                    CreateMode::Create,
                    JobTier::OnDemand,
                    PreemptionOutcome::Move,
                    false,
                ),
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
            let _ = backend.append_create_to_shard(0, request, 1);
        }),
        ("append_exit", &|| {
            let record = ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 7,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            let _ = backend.append_exit(record);
        }),
        ("record_manifest_owner", &|| {
            let _ = backend.record_manifest_owner(job_id, [7; 32], 1);
        }),
        ("remove_manifest_owner", &|| {
            let _ = backend.remove_manifest_owner(1, [7; 32]);
        }),
    ];
    for (name, call) in calls {
        let expected = format!("rvisor-infra-api: slow log write {name}: ");
        let seen = (0..1_000).any(|_| {
            call();
            let lines = lines.lock().unwrap();
            lines.iter().any(|line| line.starts_with(&expected))
        });
        assert!(seen, "no line for {name}: {:?}", lines.lock().unwrap());
    }
}
