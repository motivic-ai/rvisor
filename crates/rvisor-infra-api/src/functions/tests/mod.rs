mod admission_tests;
mod lifecycle_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::JobState;
use rvisor_protocol::{
    JobId, JobKind, JobRuntime, JobTier, ProjectId, RECORD_VERSION, TerminateStatus,
};

use crate::function_store::{
    FUNCTION_CACHE_AGE_HEADER, FunctionBackingError, FunctionStoreBacking,
    MAX_ENCODED_REPLICAS_PER_REVISION, MAX_ENCODED_STRING_LEN, MemoryFunctionBacking, decode_entry,
    encode_entry, function_store_key,
};
use crate::http::HttpRequest;
use crate::json::JsonValue;
use crate::routes::{ApiState, now_unix_ms};
use crate::tenancy::AuthIdentity;

use super::admission::{FAST_ADMISSION_HOOK, FastAdmissionHook, FastAdmissionHookPoint};
use super::cas_loop::{
    PendingSlotOutcome, resolve_intents, resolve_revision_spawn_digests,
    resolve_revision_spec_digest, spawn_one_replica_slot, try_cas_step,
};
use super::model::{MAX_REPLICA_SLOT_SKIPS, job_runtime_as_str, parse_job_runtime};
use super::store::CasEntryError;

use super::*;

#[test]
fn vivid_function_runtime_is_refused_by_name() {
    assert_eq!(parse_job_runtime("bare"), Ok(JobRuntime::Bare));
    let refusal = parse_job_runtime("vivid").unwrap_err();
    assert!(refusal.contains("`vivid` runs sandboxes only"), "{refusal}");
    assert_eq!(job_runtime_as_str(JobRuntime::Vivid), "vivid");
}

#[test]
fn a_record_with_the_vivid_function_runtime_is_not_stored() {
    let store = FunctionPoolStore::new();
    let mut rec = FunctionPoolRecord::new(1, "infer", 42);
    rec.image = Some("registry.local/infer:v1".into());
    rec.runtime = JobRuntime::Vivid;
    assert!(matches!(
        store.create(rec),
        Err(FunctionPoolError::InvalidInput(ref msg)) if msg.contains("`vivid` runs sandboxes only")
    ));
    assert!(store.list_all().is_empty());
}

#[test]
fn name_validation_enforces_dns_label_rules() {
    for good in ["a", "0", "infer", "my-func-1", &"a".repeat(63)] {
        assert!(validate_function_name(good).is_ok(), "expected ok: {good}");
    }
    for bad in [
        "",
        "-abc",
        "abc-",
        "Upper",
        "under_score",
        "has space",
        "has.dot",
        &"a".repeat(64),
    ] {
        assert!(
            validate_function_name(bad).is_err(),
            "expected err: {bad:?}"
        );
    }
}

#[test]
fn store_crud_and_atomic_validation() {
    let store = FunctionPoolStore::new();
    let mut rec = FunctionPoolRecord::new(1, "infer", 42);
    rec.image = Some("registry.local/infer:v1".into());
    let created = store.create(rec).unwrap();
    assert_eq!(created.tier, JobTier::Spot);
    assert_eq!(created.runtime, JobRuntime::Warden);
    assert_eq!(created.min_replicas, 0);
    assert_eq!(created.max_replicas, 16);
    assert!(created.created_at_unix_ms > 0);

    // Duplicate rejected.
    let mut dup = FunctionPoolRecord::new(1, "infer", 42);
    dup.image = Some("registry.local/infer:v1".into());
    assert!(matches!(
        store.create(dup),
        Err(FunctionPoolError::AlreadyExists { tenant_id: 1, .. })
    ));

    // Invalid PATCH leaves stored record untouched.
    let err = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                min_replicas: Some(20),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, FunctionPoolError::InvalidInput(_)));
    assert_eq!(store.get(1, "infer").unwrap().min_replicas, 0);

    // Valid PATCH updates atomically.
    let updated = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                min_replicas: Some(2),
                max_replicas: Some(32),
                queue_age_target_ms: Some(Some(500)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.min_replicas, 2);
    assert_eq!(updated.max_replicas, 32);
    assert_eq!(updated.queue_age_target_ms, Some(500));
    assert!(updated.updated_at_unix_ms >= updated.created_at_unix_ms);

    // Clearing queue_age_target_ms works.
    let cleared = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                queue_age_target_ms: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cleared.queue_age_target_ms, None);

    // Delete.
    assert!(store.delete(1, "infer"));
    assert!(!store.delete(1, "infer"));
    assert!(store.get(1, "infer").is_none());
}

#[test]
fn store_revisions_rollback_retire_expected_revision_and_cap() {
    let store = FunctionPoolStore::new();
    let mut rec = FunctionPoolRecord::new(1, "infer", 101);
    rec.image = Some("registry.local/infer:v1".into());
    store.create(rec).unwrap();

    // Revision 0 is rejected before tenant lookup (no existence oracle).
    for tid in [1u64, 2] {
        assert!(matches!(
            store.rollback(tid, "infer", 0),
            Err(FunctionPoolError::InvalidInput(ref msg)) if msg.contains(">= 1")
        ));
        assert!(matches!(
            store.retire_revision(tid, "infer", 0),
            Err(FunctionPoolError::InvalidInput(ref msg)) if msg.contains(">= 1")
        ));
    }

    // Failed updates leave current record, revisions, and highest_revision untouched.
    // `expected_revision` checks against `entry.current.revision` (1), on both code and scaling PATCHes.
    assert!(matches!(
        store.update(
            1,
            "infer",
            FunctionPoolUpdate {
                image: Some(Some("registry.local/infer:v2".into())),
                expected_revision: Some(99),
                ..Default::default()
            },
        ),
        Err(FunctionPoolError::RevisionConflict {
            expected: 99,
            actual: Some(1),
        })
    ));
    assert!(matches!(
        store.update(
            1,
            "infer",
            FunctionPoolUpdate {
                min_replicas: Some(4),
                expected_revision: Some(2),
                ..Default::default()
            },
        ),
        Err(FunctionPoolError::RevisionConflict {
            expected: 2,
            actual: Some(1),
        })
    ));
    assert_eq!(store.get(1, "infer").unwrap().min_replicas, 0);
    assert_eq!(store.revisions(1, "infer").unwrap().len(), 1);

    // Scaling PATCH with matching expected_revision == current revision (1) succeeds.
    let scaled = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                min_replicas: Some(1),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scaled.revision, 1);
    assert_eq!(scaled.min_replicas, 1);

    let rev1_qid = store.get(1, "infer").unwrap().queue_object_id;
    assert_ne!(rev1_qid, 0);

    // Create rev 2 (auto-provisions a distinct non-zero queue_object_id), roll back to rev 1:
    // rev 1's original queue_object_id is restored, and highest_revision never goes backwards (next is 3).
    let v2 = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                image: Some(Some("registry.local/infer:v2".into())),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(v2.revision, 2);
    assert_ne!(v2.queue_object_id, 0);
    assert_ne!(v2.queue_object_id, rev1_qid);
    let rolled = store.rollback(1, "infer", 1).unwrap();
    assert_eq!(rolled.revision, 1);
    assert_eq!(rolled.queue_object_id, rev1_qid);

    let v3 = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                image: Some(Some("registry.local/infer:v3".into())),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(v3.revision, 3);
    assert_ne!(v3.queue_object_id, rev1_qid);
    assert_ne!(v3.queue_object_id, v2.queue_object_id);
    store.retire_revision(1, "infer", 2).unwrap();

    // Cap: fill to MAX_FUNCTION_REVISIONS, reject overflow atomically, retire frees one slot
    // while highest_revision keeps advancing monotonically.
    for q in 200u64..(200 + (MAX_FUNCTION_REVISIONS as u64 - 2)) {
        store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some(format!("registry.local/infer:q{q}"))),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    assert_eq!(
        store.revisions(1, "infer").unwrap().len(),
        MAX_FUNCTION_REVISIONS
    );

    let cap_err = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                image: Some(Some("registry.local/infer:overflow".into())),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(
        cap_err,
        FunctionPoolError::InvalidInput(ref msg) if msg.contains("retire")
    ));
    assert_eq!(
        store.revisions(1, "infer").unwrap().len(),
        MAX_FUNCTION_REVISIONS
    );

    store.retire_revision(1, "infer", 1).unwrap();
    let after_retire = store
        .update(
            1,
            "infer",
            FunctionPoolUpdate {
                image: Some(Some("registry.local/infer:after-retire".into())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(after_retire.revision, 18);
    assert_eq!(
        store.revisions(1, "infer").unwrap().len(),
        MAX_FUNCTION_REVISIONS
    );
}

#[test]
fn replica_request_id_is_stable_per_slot_and_unique_per_store() {
    let store_a = FunctionPoolStore::new();
    let store_b = FunctionPoolStore::new();

    let id0 = store_a.replica_request_id(1, 7, "infer", 1, 0);
    assert_eq!(id0, store_a.replica_request_id(1, 7, "infer", 1, 0));
    assert_ne!(id0, store_a.replica_request_id(1, 7, "infer", 1, 1));
    assert_ne!(id0, store_a.replica_request_id(1, 7, "infer", 2, 0));
    assert_ne!(id0, store_a.replica_request_id(1, 8, "infer", 1, 0));
    assert_ne!(id0, store_a.replica_request_id(1, 7, "other", 1, 0));
    assert_ne!(id0, store_a.replica_request_id(2, 7, "infer", 1, 0));
    assert_ne!(id0, store_b.replica_request_id(1, 7, "infer", 1, 0));
}

const TEST_SPEC_HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(super) fn test_http_req(
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &str,
) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.map(ToOwned::to_owned),
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.as_bytes().to_vec(),
        keep_alive: false,
    }
}

struct InProcessWorker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    term_handle: Option<JoinHandle<()>>,
    placer_handle: Option<JoinHandle<()>>,
    terminates_received: Arc<Mutex<Vec<JobId>>>,
    fail_next_terminates: Arc<std::sync::atomic::AtomicUsize>,
}

impl InProcessWorker {
    fn start(log: rvisor_infra_log::SharedShardLog, auto_place: bool) -> Self {
        use rvisor_infra_log::ReadyReport;
        use rvisor_infra_log::rpc::WorkerSummary;
        use rvisor_protocol::{
            Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, LeaseTerm, PlacementEpoch,
            PlacementRecord, TerminateResponse, WorkerId, WorkerMessage,
        };
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        const WORKER_ID: WorkerId = 77;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        log.register_worker(WorkerSummary {
            worker_id: WORKER_ID,
            identity: "in-proc-test-worker".into(),
            spiffe_uri: String::new(),
            listen_addr: addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 64_000,
            free_cpu_millis: 64_000,
            total_memory_mib: 65_536,
            free_memory_mib: 65_536,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });

        let stop = Arc::new(AtomicBool::new(false));
        let terminates_received = Arc::new(Mutex::new(Vec::new()));
        let fail_next_terminates = Arc::new(AtomicUsize::new(0));

        let stop_term = Arc::clone(&stop);
        let log_term = log.clone();
        let rec_term = Arc::clone(&terminates_received);
        let fail_term = Arc::clone(&fail_next_terminates);
        let term_handle = thread::spawn(move || {
            while !stop_term.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, WorkerMessage::TerminateRequest(req))) =
                            WorkerMessage::decode_frame(&full)
                        else {
                            continue;
                        };
                        rec_term.lock().unwrap().push(req.job_id);
                        if fail_term
                            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                            .is_ok()
                        {
                            continue;
                        }
                        let _ = log_term.append_exit(
                            rvisor_protocol::LeaderTerm(1),
                            ExitRecord {
                                record_version: RECORD_VERSION,
                                job_id: req.job_id,
                                reason: ExitReason::Exited,
                                worker_id: WORKER_ID,
                                epoch: PlacementEpoch(1),
                                attempt: Attempt(1),
                                exit_code: 0,
                                exited_at_unix_ms: now_unix_ms(),
                                cpu_usec_total: 0,
                                mem_byte_ms_total: 0,
                            },
                        );
                        let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                            job_id: req.job_id,
                            status: TerminateStatus::AlreadyExited,
                        });
                        if let Ok(wire) = reply.encode_frame(hdr.correlation_id) {
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let placer_handle = if auto_place {
            let stop_p = Arc::clone(&stop);
            let log_p = log;
            Some(thread::spawn(move || {
                while !stop_p.load(Ordering::Acquire) {
                    for job in log_p.list_jobs() {
                        if job.state == JobState::Pending
                            && log_p
                                .append_placement(
                                    rvisor_protocol::LeaderTerm(1),
                                    PlacementRecord::assigned(
                                        job.job_id,
                                        WORKER_ID,
                                        Attempt(1),
                                        PlacementEpoch(1),
                                        0,
                                        0,
                                        1_000,
                                    ),
                                )
                                .is_ok()
                        {
                            log_p.report_ready(ReadyReport {
                                job_id: job.job_id,
                                attempt: Attempt(1),
                                epoch: PlacementEpoch(1),
                                ready: true,
                                control_endpoint: format!(
                                    "unix:///tmp/fn-test-{}-{}.sock",
                                    job.job_id.shard, job.job_id.sequence
                                ),
                                error_code: 0,
                                error_message: String::new(),
                            });
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }))
        } else {
            None
        };

        Self {
            stop,
            term_handle: Some(term_handle),
            placer_handle,
            terminates_received,
            fail_next_terminates,
        }
    }

    fn place_now(log: &rvisor_infra_log::SharedShardLog, job_id: JobId) {
        use rvisor_infra_log::ReadyReport;
        use rvisor_protocol::{Attempt, PlacementEpoch, PlacementRecord};
        let _ = log.append_placement(
            rvisor_protocol::LeaderTerm(1),
            PlacementRecord::assigned(job_id, 77, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        );
        log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: format!(
                "unix:///tmp/fn-test-{}-{}.sock",
                job_id.shard, job_id.sequence
            ),
            error_code: 0,
            error_message: String::new(),
        });
    }
}

impl Drop for InProcessWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.term_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.placer_handle.take() {
            let _ = h.join();
        }
    }
}

pub(super) fn make_test_api_state_with_backend(
    backend: crate::ApiBackend,
    backing: Arc<dyn FunctionStoreBacking>,
) -> Arc<ApiState> {
    use crate::backend::LogBackend;
    use crate::directory::{IngressDirectory, TenantAliasDirectory};
    use crate::internal_ingress::{SignRateLimiter, VersionWaiterSlots, WakeDemandTracker};
    use crate::tenancy::TenantRegistry;
    use crate::{CertificateKeySource, IngressSignRateLimit};
    use std::sync::atomic::AtomicBool;

    Arc::new(ApiState {
        backend: LogBackend::from_config(backend, Duration::from_secs(1))
            .expect("test log backend"),
        admin_key: None,
        ingress_signer_key: None,
        tenants: TenantRegistry::new(),
        aliases: TenantAliasDirectory::new(),
        ingress: IngressDirectory::default(),
        certs: CertificateKeySource::new(),
        service_tokens: crate::service_auth::ServiceTokenStore::new(),
        router_tokens: crate::router_tokens::RouterTokenStore::new(),
        functions: Arc::new(FunctionPoolStore::with_backing(backing, None)),
        workflows: crate::workflows::WorkflowStore::new(),
        secrets: crate::secrets::SecretStoreHandle::in_memory(),
        billing: crate::billing::BillingStoreHandle::in_memory(),
        image_builds: crate::image_builds::ImageBuildStore::new(),
        context_upload_limits: crate::image_build_contexts::ContextUploadLimits::default(),
        context_upload_slots: crate::image_build_contexts::ContextUploadSlots::new(1),
        ingress_wakeup_handler: None,
        wake_demand: WakeDemandTracker::new(),
        version_waiters: VersionWaiterSlots::new(1),
        ingress_remote_signer: None,
        ingress_sign_limiter: SignRateLimiter::new(IngressSignRateLimit::default()),
        cron_triggers: crate::cron::CronTriggerStore::new(),
        membership: None,
        spec_store: None,
        worker_rpc_timeout: Duration::from_secs(1),
        worker_mtls: None,
        terminate_wait_timeout: Duration::from_secs(2),
        default_wait_timeout_ms: 1000,
        enable_batch_tier: false,
        stop: Arc::new(AtomicBool::new(false)),
        attaches: crate::console::AttachSlots::new(1),
        execs: crate::exec::ExecSlots::new(1),
        peer_key: None,
        tunnel_token_key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[0u8; 32]),
        tunnel_watch_rounds: std::sync::atomic::AtomicU64::new(0),
        attach_ticket_issuer: None,
        attach_ticket_ttl_ms: rvisor_protocol::DEFAULT_ATTACH_TICKET_TTL_MS,
        attach_ticket_edge_addr: None,
        data_grant_issuer: None,
        data_grant_audience: None,
        data_grant_default_ttl_ms: crate::DEFAULT_DATA_GRANT_TTL_MS,
        admission_hold: ADMISSION_HOLD,
        admission_valid_ms: ADMISSION_VALID,
        admission_sample_stale: ADMISSION_SAMPLE_STALE,
        clock: None,
        snapshots: crate::routes::SnapshotIdMap::new(),
        idle_tracker: Arc::new(crate::idle_pause::IdleActivityTracker::new()),
        named_registry: crate::named_registry::NamedRegistryHandle::in_memory(),
        bucket_mounts: crate::bucket_mounts::BucketMountRegistry::new(),
        self_weak: std::sync::OnceLock::new(),
        resume_ready_in_flight: std::sync::Mutex::new(std::collections::HashSet::new()),
        control_store: None,
        history: crate::control_store::HistoryStore::in_memory(),
        idle_pause_lease: Arc::new(crate::control_store::SingletonLeaseGate::always_leader(
            crate::control_store::CONTROL_LEASE_IDLE_PAUSE,
        )),
        tunnel_watcher_lease: Arc::new(crate::control_store::SingletonLeaseGate::always_leader(
            crate::control_store::CONTROL_LEASE_TUNNEL_WATCHER,
        )),
        region_fallback: None,
        meshes: Arc::new(crate::meshes::MeshStore::in_memory()),
    })
}

pub(super) fn make_test_api_state(
    log: rvisor_infra_log::SharedShardLog,
    backing: Arc<dyn FunctionStoreBacking>,
) -> Arc<ApiState> {
    make_test_api_state_with_backend(crate::ApiBackend::EmbeddedLog(log), backing)
}

pub(super) fn live_fn_jobs(log: &rvisor_infra_log::SharedShardLog) -> Vec<JobId> {
    log.list_jobs()
        .into_iter()
        .filter(|j| {
            j.state != JobState::Exited
                && log
                    .query_job(j.job_id)
                    .create_request
                    .is_some_and(|r| r.kind == JobKind::Function)
        })
        .map(|j| j.job_id)
        .collect()
}

pub(super) fn seed_pending_slot_entry(
    backing: &MemoryFunctionBacking,
    tenant_id: ProjectId,
    name: &str,
    desired: u32,
    include_rev2_current: bool,
) -> FunctionPoolEntry {
    let mut rec = FunctionPoolRecord::new(tenant_id, name, 501);
    rec.spec_digest = Some(TEST_SPEC_HEX.to_owned());
    rec.min_replicas = 0;
    rec.max_replicas = 8;
    let rev1 = StoredRevision {
        meta: FunctionRevision {
            revision: 1,
            image: None,
            spec_digest: Some(TEST_SPEC_HEX.to_owned()),
            init_snapshot_id: None,
            queue_object_id: 501,
            created_at_unix_ms: 1_700_000_000_000,
        },
        desired_replicas: desired,
        next_replica_slot: 1,
        admission_hold_until_unix_ms: 0,
        replicas: Vec::new(),
        pending_slots: vec![0],
    };
    let mut revisions = BTreeMap::from([(1, rev1)]);
    let highest_revision = if include_rev2_current {
        rec.revision = 2;
        rec.queue_object_id = 502;
        revisions.insert(
            2,
            StoredRevision::new(FunctionRevision {
                revision: 2,
                image: None,
                spec_digest: Some(TEST_SPEC_HEX.to_owned()),
                init_snapshot_id: None,
                queue_object_id: 502,
                created_at_unix_ms: 1_700_000_000_001,
            }),
        );
        2
    } else {
        1
    };
    let entry = FunctionPoolEntry {
        generation: 1,
        slot_seed: [0x5a; 16],
        current: rec,
        highest_revision,
        revisions,
    };
    let encoded = encode_entry(&entry).unwrap();
    backing
        .cas(&function_store_key(tenant_id, name), None, Some(&encoded))
        .unwrap();
    entry
}

pub(super) fn precreate_slot_job(
    state: &ApiState,
    entry: &FunctionPoolEntry,
    revision: u64,
    slot: u64,
) -> JobId {
    let digest = resolve_revision_spec_digest(&entry.revisions[&revision].meta).unwrap();
    match spawn_one_replica_slot(
        state,
        &entry.current,
        entry.slot_seed,
        entry.generation,
        revision,
        slot,
        digest,
        [0u8; 32],
    )
    .expect("precreate slot job")
    {
        PendingSlotOutcome::Created { job_id, .. } => job_id,
        PendingSlotOutcome::SkipSlot => panic!("unexpected skip on fresh slot"),
    }
}

#[test]
fn stale_read_never_overwrites_newer_cache_entry_without_lock() {
    use std::sync::mpsc;

    struct PausingGetBacking {
        inner: Arc<MemoryFunctionBacking>,
        pause_next_get: std::sync::atomic::AtomicBool,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl FunctionStoreBacking for PausingGetBacking {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            let res = self.inner.get(key);
            if self.pause_next_get.swap(false, Ordering::AcqRel) {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            res
        }

        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            self.inner.cas(key, expected, new_value)
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let backing = Arc::new(PausingGetBacking {
        inner: Arc::new(MemoryFunctionBacking::new()),
        pause_next_get: std::sync::atomic::AtomicBool::new(false),
        entered_tx: Mutex::new(Some(entered_tx)),
        resume_rx: Mutex::new(Some(resume_rx)),
    });
    let store = Arc::new(FunctionPoolStore::with_backing(backing.clone(), None));

    let mut rec = FunctionPoolRecord::new(1, "race-cache", 10);
    rec.image = Some("img:v1".to_owned());
    rec.min_replicas = 1;
    store.create(rec).unwrap();

    // Pause the reader thread right after reading V1 (min_replicas=1) from the backing,
    // before load_entry_fresh applies V1 into the cache.
    backing.pause_next_get.store(true, Ordering::Release);
    let reader_store = Arc::clone(&store);
    let reader = thread::spawn(move || {
        let loaded = reader_store
            .load_entry_fresh(1, "race-cache")
            .unwrap()
            .unwrap();
        assert_eq!(loaded.entry.current.min_replicas, 1);
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("reader reached backing.get");

    // Commit V2 (min_replicas=5) without holding lock_function.
    store
        .update(
            1,
            "race-cache",
            FunctionPoolUpdate {
                min_replicas: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(store.get(1, "race-cache").unwrap().min_replicas, 5);

    // Resume the stale reader; its epoch check must discard V1 so the cache keeps V2.
    resume_tx.send(()).unwrap();
    reader.join().unwrap();
    assert_eq!(
        store.get(1, "race-cache").unwrap().min_replicas,
        5,
        "stale read must never overwrite a newer cached write"
    );
}

#[test]
fn oversized_strings_and_max_replicas_return_400_and_encode_failure_is_500() {
    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let backing = Arc::new(MemoryFunctionBacking::new());
    let state = make_test_api_state(log, backing);
    let auth = AuthIdentity::Tenant(1);

    // 0. Caller-supplied `queue_object_id` on create -> 400.
    let req = test_http_req(
        "POST",
        "/v1/functions",
        None,
        r#"{"name":"ok-fn","queue_object_id":10,"image":"img:v1"}"#,
    );
    assert_eq!(dispatch_functions(&req, auth, &state).status, 400);

    // 1. Oversized `image` on create -> 400.
    let big_str = "a".repeat(MAX_ENCODED_STRING_LEN + 1);
    let req = test_http_req(
        "POST",
        "/v1/functions",
        None,
        &format!(r#"{{"name":"ok-fn","image":"{big_str}"}}"#),
    );
    let resp = dispatch_functions(&req, auth, &state);
    assert_eq!(resp.status, 400);

    // 2. Oversized `spec_digest` on create -> 400.
    let req = test_http_req(
        "POST",
        "/v1/functions",
        None,
        &format!(r#"{{"name":"ok-fn","spec_digest":"{big_str}"}}"#),
    );
    let resp = dispatch_functions(&req, auth, &state);
    assert_eq!(resp.status, 400);

    // 3. Oversized `max_replicas` on create -> 400.
    let too_many = MAX_ENCODED_REPLICAS_PER_REVISION + 1;
    let req = test_http_req(
        "POST",
        "/v1/functions",
        None,
        &format!(r#"{{"name":"ok-fn","image":"img:v1","max_replicas":{too_many}}}"#),
    );
    let resp = dispatch_functions(&req, auth, &state);
    assert_eq!(resp.status, 400);

    // Create a valid pool, then verify public response shape and PATCH rejections.
    let req = test_http_req(
        "POST",
        "/v1/functions",
        None,
        r#"{"name":"ok-fn","image":"img:v1"}"#,
    );
    let create_resp = dispatch_functions(&req, auth, &state);
    assert_eq!(create_resp.status, 201);
    let create_json =
        crate::json::parse_json(std::str::from_utf8(&create_resp.body).unwrap()).unwrap();
    let create_obj = create_json.as_object().unwrap();
    let fid = create_obj.get("id").and_then(JsonValue::as_str).unwrap();
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_FUNC, fid).is_ok(),
        "expected func-* id, got {fid}"
    );
    assert!(!create_obj.contains_key("queue_object_id"));
    assert!(!create_obj.contains_key("spec_digest"));
    assert!(!create_obj.contains_key("shape_class"));
    assert!(!create_obj.contains_key("next_revision"));

    let patch_qid = test_http_req(
        "PATCH",
        "/v1/functions/ok-fn",
        None,
        r#"{"queue_object_id":99}"#,
    );
    assert_eq!(dispatch_functions(&patch_qid, auth, &state).status, 400);

    let patch_img = test_http_req(
        "PATCH",
        "/v1/functions/ok-fn",
        None,
        &format!(r#"{{"image":"{big_str}"}}"#),
    );
    assert_eq!(dispatch_functions(&patch_img, auth, &state).status, 400);

    let patch_digest = test_http_req(
        "PATCH",
        "/v1/functions/ok-fn",
        None,
        &format!(r#"{{"spec_digest":"{big_str}"}}"#),
    );
    assert_eq!(dispatch_functions(&patch_digest, auth, &state).status, 400);

    let patch_max = test_http_req(
        "PATCH",
        "/v1/functions/ok-fn",
        None,
        &format!(r#"{{"max_replicas":{too_many}}}"#),
    );
    assert_eq!(dispatch_functions(&patch_max, auth, &state).status, 400);

    // 4. Residual encode failure (bypassing validate) returns non-retryable 500 internal_error.
    let mut unencodable = state
        .functions
        .load_entry_fresh(1, "ok-fn")
        .unwrap()
        .unwrap();
    unencodable.entry.current.image = Some("z".repeat(MAX_ENCODED_STRING_LEN + 1));
    let err = state
        .functions
        .cas_entry(1, "ok-fn", Some(&unencodable.raw), Some(&unencodable.entry))
        .expect_err("oversized entry must fail encode");
    assert!(matches!(err, CasEntryError::Encode(_)));
    let Err(step_resp) = try_cas_step(
        &state,
        1,
        "ok-fn",
        &unencodable.raw,
        Some(&unencodable.entry),
    ) else {
        panic!("try_cas_step must return HTTP 500 on encode error");
    };
    assert_eq!(step_resp.status, 500);
    assert!(
        !step_resp
            .extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("retry-after")),
        "500 internal_error must not carry Retry-After"
    );
    assert_eq!(step_resp.content_type, "application/json");
    let body = String::from_utf8(step_resp.body).unwrap();
    assert!(body.contains("\"error\":\"internal_error\""), "body={body}");
}

#[test]
fn init_snapshot_id_wires_manifest_digest_for_pool_variant_cold_boot_and_fail_closed() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-fn-init-snap-")
        .tempdir()
        .expect("tempdir");
    let log = rvisor_infra_log::SharedShardLog::new(
        rvisor_infra_log::ShardLog::open(dir.path(), 0, rvisor_protocol::LeaderTerm(1))
            .expect("open ShardLog"),
    );
    let backing = Arc::new(MemoryFunctionBacking::new());
    let state = make_test_api_state(log.clone(), backing);

    let make_seed_job = |tenant_id: ProjectId, req_byte: u8| -> JobId {
        let now_ms = now_unix_ms();
        let req = rvisor_protocol::JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Warden,
            shape_class: 0,
            tenant_id,
            request_id: [req_byte; 16],
            manifest_digest: [0u8; 32],
            spec_digest: [0x11u8; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: now_ms.saturating_add(60_000),
            flags: rvisor_protocol::CreateFlags::new(
                rvisor_protocol::CreateMode::Create,
                JobTier::Spot,
                rvisor_protocol::PreemptionOutcome::Terminate,
                false,
            ),
            policy_id: 0,
            affinity_hint: rvisor_protocol::AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        log.append_create(Some(rvisor_protocol::LeaderTerm(1)), req, now_ms)
            .expect("append seed create")
            .job_id
    };

    let seed_10 = make_seed_job(10, 0x01);
    let seed_20 = make_seed_job(20, 0x02);
    let pool_manifest = [0xAAu8; 32];
    let variant_manifest = [0xBBu8; 32];
    let other_manifest = [0xCCu8; 32];

    log.record_manifest_owner(seed_10, pool_manifest, 0)
        .expect("record pool manifest owner");
    log.record_manifest_owner(seed_10, variant_manifest, 0)
        .expect("record variant manifest owner");
    log.record_manifest_owner(seed_20, other_manifest, 0)
        .expect("record tenant 20 manifest owner");

    let pool_snap_id = state.snapshots.register(10, pool_manifest);
    let variant_snap_id = state.snapshots.register(10, variant_manifest);
    let other_snap_id = state.snapshots.register(20, other_manifest);

    // 1. Pool-level init_snapshot_id resolves to pool_manifest and is written to JobCreateRequest.
    let mut warm_rec = FunctionPoolRecord::new(10, "warm-pool", 1);
    warm_rec.spec_digest = Some(TEST_SPEC_HEX.to_owned());
    warm_rec.init_snapshot = true;
    warm_rec.init_snapshot_id = Some(pool_snap_id.clone());
    let warm_entry = state
        .functions
        .create_entry(warm_rec)
        .expect("create warm-pool");
    let (spec_digest, manifest_digest) =
        resolve_revision_spawn_digests(&state, &warm_entry.current, &warm_entry.revisions[&1].meta)
            .expect("resolve pool init_snapshot_id");
    assert_eq!(manifest_digest, pool_manifest);
    let PendingSlotOutcome::Created {
        job_id: warm_job_id,
        ..
    } = spawn_one_replica_slot(
        &state,
        &warm_entry.current,
        warm_entry.slot_seed,
        warm_entry.generation,
        1,
        0,
        spec_digest,
        manifest_digest,
    )
    .expect("spawn warm replica")
    else {
        panic!("expected Created for warm replica");
    };
    let warm_create = log
        .query_job(warm_job_id)
        .create_request
        .expect("warm create request");
    assert_eq!(warm_create.manifest_digest, pool_manifest);
    assert_eq!(warm_create.spec_digest, spec_digest);

    // 2. Per-variant init_snapshot_id stored in parent FunctionPoolRecord.variants[] is resolved
    //    when scaling the backing variant pool even if the backing pool omits spec_digest.
    state
        .functions
        .create_template(crate::variant_pools::ServerTemplateSpec {
            name: "llm-shell".to_owned(),
            tenant_id: 10,
            service_id: Some("svc-llm".to_owned()),
            base_image: Some("registry.local/vllm:v1".to_owned()),
            base_snapshot_id: None,
            init_snapshot: true,
            default_variant: Some("llama-8b".to_owned()),
            variant_rules: Vec::new(),
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
        })
        .expect("create parent template");
    state
        .functions
        .upsert_variant_pool(crate::variant_pools::VariantPoolSpec {
            variant: "llama-8b".to_owned(),
            template_name: "llm-shell".to_owned(),
            tenant_id: 10,
            service_id: "svc-llm--llama-8b".to_owned(),
            init_snapshot: true,
            init_snapshot_id: Some(variant_snap_id.clone()),
            env: BTreeMap::new(),
            gpu_kind: None,
            gpu_count: 0,
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
        })
        .expect("attach llama-8b variant");

    let mut variant_backing = FunctionPoolRecord::new(10, "svc-llm--llama-8b", 1);
    variant_backing.image = Some("registry.local/vllm:v1".to_owned());
    let variant_entry = state
        .functions
        .create_entry(variant_backing)
        .expect("create variant backing pool");
    let (v_spec, v_manifest) = resolve_revision_spawn_digests(
        &state,
        &variant_entry.current,
        &variant_entry.revisions[&1].meta,
    )
    .expect("resolve per-variant init_snapshot_id");
    assert_eq!(v_spec, [0u8; 32]);
    assert_eq!(v_manifest, variant_manifest);
    let PendingSlotOutcome::Created {
        job_id: variant_job_id,
        ..
    } = spawn_one_replica_slot(
        &state,
        &variant_entry.current,
        variant_entry.slot_seed,
        variant_entry.generation,
        1,
        0,
        v_spec,
        v_manifest,
    )
    .expect("spawn variant replica")
    else {
        panic!("expected Created for variant replica");
    };
    assert_eq!(
        log.query_job(variant_job_id)
            .create_request
            .unwrap()
            .manifest_digest,
        variant_manifest
    );

    // 3. Cold boot when init_snapshot_id is None leaves manifest_digest zeroed.
    let mut cold_rec = FunctionPoolRecord::new(10, "cold-pool", 1);
    cold_rec.spec_digest = Some(TEST_SPEC_HEX.to_owned());
    let cold_entry = state
        .functions
        .create_entry(cold_rec)
        .expect("create cold-pool");
    let (c_spec, c_manifest) =
        resolve_revision_spawn_digests(&state, &cold_entry.current, &cold_entry.revisions[&1].meta)
            .expect("resolve cold boot");
    assert_eq!(c_manifest, [0u8; 32]);
    let PendingSlotOutcome::Created {
        job_id: cold_job_id,
        ..
    } = spawn_one_replica_slot(
        &state,
        &cold_entry.current,
        cold_entry.slot_seed,
        cold_entry.generation,
        1,
        0,
        c_spec,
        c_manifest,
    )
    .expect("spawn cold replica")
    else {
        panic!("expected Created for cold replica");
    };
    assert_eq!(
        log.query_job(cold_job_id)
            .create_request
            .unwrap()
            .manifest_digest,
        [0u8; 32]
    );

    // 4. Fail-closed on unresolvable snapshot ID or another tenant's snapshot ID.
    let missing_snap =
        rvisor_common::id::format_opaque_id_u64(rvisor_common::id::ID_PREFIX_SNAP, 0x9999);
    let mut bad_rev = warm_entry.revisions[&1].meta.clone();
    bad_rev.init_snapshot_id = Some(missing_snap);
    let err_missing = resolve_revision_spawn_digests(&state, &warm_entry.current, &bad_rev)
        .expect_err("unresolvable init_snapshot_id must fail closed");
    assert_eq!(err_missing.status, 404);
    assert!(
        String::from_utf8_lossy(&err_missing.body).contains("init_snapshot_not_found"),
        "body={}",
        String::from_utf8_lossy(&err_missing.body)
    );

    bad_rev.init_snapshot_id = Some(other_snap_id);
    let err_foreign = resolve_revision_spawn_digests(&state, &warm_entry.current, &bad_rev)
        .expect_err("foreign tenant init_snapshot_id must fail closed");
    assert_eq!(err_foreign.status, 404);
    assert!(
        String::from_utf8_lossy(&err_foreign.body).contains("init_snapshot_not_found"),
        "body={}",
        String::from_utf8_lossy(&err_foreign.body)
    );
}
