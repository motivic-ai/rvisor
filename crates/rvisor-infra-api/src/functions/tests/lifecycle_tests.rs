use super::*;

#[test]
fn pending_slot_with_existing_log_job_resolved_by_scale_delete_retire_and_status() {
    // Sub-case A: scale-up tracks existing job and creates no second one.
    {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let entry = seed_pending_slot_entry(&backing, 1, "fn-scale", 1, false);
        let pre_job = precreate_slot_job(&state, &entry, 1, 0);
        InProcessWorker::place_now(&log, pre_job);

        let req = test_http_req(
            "POST",
            "/v1/internal/functions/scale",
            None,
            r#"{"tenant_id":1,"name":"fn-scale","revision":1,"desired_replicas":1,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
        );
        let resp = handle_internal_scale_function(&req, &state);
        assert_eq!(resp.status, 200);
        assert_eq!(live_fn_jobs(&log), vec![pre_job]);
        let stored = state
            .functions
            .load_entry_fresh(1, "fn-scale")
            .unwrap()
            .unwrap()
            .entry;
        assert!(stored.revisions[&1].pending_slots.is_empty());
        assert_eq!(stored.revisions[&1].replicas.len(), 1);
        assert_eq!(stored.revisions[&1].replicas[0].job_id, pre_job);
    }

    // Sub-case B: delete terminates existing pending-slot job and removes entry.
    {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let entry = seed_pending_slot_entry(&backing, 1, "fn-del", 1, false);
        let pre_job = precreate_slot_job(&state, &entry, 1, 0);
        InProcessWorker::place_now(&log, pre_job);

        let req = test_http_req("DELETE", "/v1/functions/fn-del", None, "");
        let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
        assert_eq!(resp.status, 200);
        assert!(live_fn_jobs(&log).is_empty());
        assert!(
            state
                .functions
                .load_entry_fresh(1, "fn-del")
                .unwrap()
                .is_none()
        );
    }

    // Sub-case C: retire of that revision terminates it and removes the revision.
    {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let entry = seed_pending_slot_entry(&backing, 1, "fn-retire", 1, true);
        let pre_job = precreate_slot_job(&state, &entry, 1, 0);
        InProcessWorker::place_now(&log, pre_job);

        let req = test_http_req("DELETE", "/v1/functions/fn-retire/revisions/1", None, "");
        let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
        assert_eq!(resp.status, 200);
        assert!(live_fn_jobs(&log).is_empty());
        let stored = state
            .functions
            .load_entry_fresh(1, "fn-retire")
            .unwrap()
            .unwrap()
            .entry;
        assert!(!stored.revisions.contains_key(&1));
    }

    // Sub-case D: status path prune resolves it.
    {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let entry = seed_pending_slot_entry(&backing, 1, "fn-status", 1, false);
        assert!(state.functions.poll_now());
        let pre_job = precreate_slot_job(&state, &entry, 1, 0);
        InProcessWorker::place_now(&log, pre_job);

        let req = test_http_req("GET", "/v1/functions/fn-status/status", None, "");
        let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
        assert_eq!(resp.status, 200);
        assert_eq!(live_fn_jobs(&log), vec![pre_job]);
        let stored = state
            .functions
            .load_entry_fresh(1, "fn-status")
            .unwrap()
            .unwrap()
            .entry;
        assert!(stored.revisions[&1].pending_slots.is_empty());
        assert_eq!(stored.revisions[&1].replicas.len(), 1);
        assert_eq!(stored.revisions[&1].replicas[0].job_id, pre_job);
    }
}

#[test]
fn pending_slot_without_log_job_resolved_by_scale_and_delete() {
    // Sub-case A: scale-up creates and tracks the pending slot.
    {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let _entry = seed_pending_slot_entry(&backing, 1, "fn-scale-new", 1, false);
        assert!(live_fn_jobs(&log).is_empty());

        let req = test_http_req(
            "POST",
            "/v1/internal/functions/scale",
            None,
            r#"{"tenant_id":1,"name":"fn-scale-new","revision":1,"desired_replicas":1,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
        );
        let resp = handle_internal_scale_function(&req, &state);
        assert_eq!(resp.status, 200);
        let live = live_fn_jobs(&log);
        assert_eq!(live.len(), 1);
        let stored = state
            .functions
            .load_entry_fresh(1, "fn-scale-new")
            .unwrap()
            .unwrap()
            .entry;
        assert!(stored.revisions[&1].pending_slots.is_empty());
        assert_eq!(stored.revisions[&1].replicas.len(), 1);
        assert_eq!(stored.revisions[&1].replicas[0].job_id, live[0]);
    }

    // Sub-case B: delete leaves no live job and removes the entry.
    {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let _entry = seed_pending_slot_entry(&backing, 1, "fn-del-new", 1, false);
        assert!(live_fn_jobs(&log).is_empty());

        let req = test_http_req("DELETE", "/v1/functions/fn-del-new", None, "");
        let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
        assert_eq!(resp.status, 200);
        assert!(live_fn_jobs(&log).is_empty());
        assert!(
            state
                .functions
                .load_entry_fresh(1, "fn-del-new")
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn stopping_live_replica_terminated_on_next_mutation() {
    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), true);
    let backing = Arc::new(MemoryFunctionBacking::new());
    let state = make_test_api_state(log.clone(), backing.clone());

    let mut entry = seed_pending_slot_entry(&backing, 1, "fn-stopping", 0, false);
    let job_id = precreate_slot_job(&state, &entry, 1, 0);
    InProcessWorker::place_now(&log, job_id);

    // Replace entry with no pending slots and one live replica marked `stopping`
    // (simulating a crash right after Step (a) of scale-down).
    let raw_before = backing
        .get(&function_store_key(1, "fn-stopping"))
        .unwrap()
        .unwrap();
    let rev1 = entry.revisions.get_mut(&1).unwrap();
    rev1.pending_slots.clear();
    rev1.replicas.push(TrackedReplica {
        job_id,
        stopping: true,
        terminate_delivered: false,
    });
    let encoded = encode_entry(&entry).unwrap();
    backing
        .cas(
            &function_store_key(1, "fn-stopping"),
            Some(&raw_before),
            Some(&encoded),
        )
        .unwrap();

    // Next mutation (PATCH) must resolve the undelivered stopping intent first.
    let req = test_http_req(
        "PATCH",
        "/v1/functions/fn-stopping",
        None,
        r#"{"buffer_replicas":1}"#,
    );
    let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
    assert_eq!(resp.status, 200);
    assert!(live_fn_jobs(&log).is_empty());
    assert_eq!(*worker.terminates_received.lock().unwrap(), vec![job_id]);
    let stored = state
        .functions
        .load_entry_fresh(1, "fn-stopping")
        .unwrap()
        .unwrap()
        .entry;
    assert!(stored.revisions[&1].replicas.is_empty());
    assert_eq!(stored.current.buffer_replicas, 1);
}

#[test]
fn interrupted_start_across_delete_and_recreate_never_attaches_or_leaks_old_job() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    // Backing wrapper for process A that pauses right before Step (c)'s CAS (the 2nd CAS
    // on the key during scale-up: 1st is Step (a) recording pending_slots, then Step (b)
    // creates the job on the log, then 2nd CAS is Step (c)).
    struct PauseOnNthCas {
        inner: Arc<MemoryFunctionBacking>,
        target_cas: usize,
        seen: AtomicUsize,
        paused_tx: Mutex<Option<mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl FunctionStoreBacking for PauseOnNthCas {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            self.inner.get(key)
        }

        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            let n = self.seen.fetch_add(1, Ordering::AcqRel) + 1;
            if n == self.target_cas {
                if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            self.inner.cas(key, expected, new_value)
        }
    }

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());

    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    // CAS #1 = create on A, CAS #2 = Step (a) pending_slots on A, CAS #3 = Step (c) on A.
    let backing_a = Arc::new(PauseOnNthCas {
        inner: Arc::clone(&shared),
        target_cas: 3,
        seen: AtomicUsize::new(0),
        paused_tx: Mutex::new(Some(paused_tx)),
        resume_rx: Mutex::new(Some(resume_rx)),
    });

    let state_a = make_test_api_state(log.clone(), backing_a);
    let state_b = make_test_api_state(log.clone(), shared.clone());

    // Process A creates "collide" (generation = 1, slot_seed = seed_a).
    let create_body = format!(
        r#"{{"name":"collide","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":701,"min_replicas":0,"max_replicas":4}}"#
    );
    let resp = dispatch_functions(
        &test_http_req("POST", "/v1/functions", None, &create_body),
        AuthIdentity::Tenant(1),
        &state_a,
    );
    assert_eq!(resp.status, 201);
    let seed_a = state_a
        .functions
        .load_entry_fresh(1, "collide")
        .unwrap()
        .unwrap()
        .entry
        .slot_seed;

    // Start scale-up on A; it will finish Step (a) and Step (b) and pause right before Step (c).
    let state_a_thread = Arc::clone(&state_a);
    let scale_a = thread::spawn(move || {
        let req = test_http_req(
            "POST",
            "/v1/internal/functions/scale",
            None,
            r#"{"tenant_id":1,"name":"collide","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
        );
        handle_internal_scale_function(&req, &state_a_thread)
    });
    paused_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("process A reached Step (c) after Step (b)");

    // Verify A's Step (b) created exactly one job on the log for the old entry.
    let old_jobs = live_fn_jobs(&log);
    assert_eq!(old_jobs.len(), 1);
    let old_job = old_jobs[0];

    // Process B deletes "collide" (which must resolve & terminate `old_job`) and recreates
    // "collide" with the same name and the same generation (1) but a new slot_seed.
    let del_resp = dispatch_functions(
        &test_http_req("DELETE", "/v1/functions/collide", None, ""),
        AuthIdentity::Tenant(1),
        &state_b,
    );
    assert_eq!(del_resp.status, 200);
    assert_eq!(log.query_job(old_job).state, JobState::Exited);

    let recreate_resp = dispatch_functions(
        &test_http_req("POST", "/v1/functions", None, &create_body),
        AuthIdentity::Tenant(1),
        &state_b,
    );
    assert_eq!(recreate_resp.status, 201);
    let new_entry = state_b
        .functions
        .load_entry_fresh(1, "collide")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(new_entry.generation, 1);
    assert_ne!(new_entry.slot_seed, seed_a);

    // Resume process A's continuation.
    resume_tx.send(()).unwrap();
    let a_resp = scale_a.join().unwrap();
    assert_eq!(a_resp.status, 200);

    // Old job must remain exited and NOT attached to the new entry; tracked replicas must
    // match the live jobs on the log exactly.
    assert_eq!(log.query_job(old_job).state, JobState::Exited);
    let final_entry = state_b
        .functions
        .load_entry_fresh(1, "collide")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(final_entry.slot_seed, new_entry.slot_seed);
    assert!(final_entry.revisions[&1].pending_slots.is_empty());
    let tracked: Vec<JobId> = final_entry.revisions[&1]
        .replicas
        .iter()
        .map(|r| r.job_id)
        .collect();
    assert!(!tracked.contains(&old_job));
    assert_eq!(tracked, live_fn_jobs(&log));
    assert_eq!(tracked.len(), 1);
}

#[test]
fn background_poll_finishes_pending_slot_without_requests() {
    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), true);
    let backing = Arc::new(MemoryFunctionBacking::new());
    let state = make_test_api_state(log.clone(), backing.clone());

    let _entry = seed_pending_slot_entry(&backing, 1, "fn-bg-poll", 1, false);
    assert!(live_fn_jobs(&log).is_empty());

    state
        .functions
        .start_poll_loop(Some(Arc::downgrade(&state)), Duration::from_millis(20));

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let loaded = state
            .functions
            .load_entry_fresh(1, "fn-bg-poll")
            .unwrap()
            .unwrap()
            .entry;
        let live = live_fn_jobs(&log);
        if loaded.revisions[&1].pending_slots.is_empty()
            && loaded.revisions[&1].replicas.len() == 1
            && live == vec![loaded.revisions[&1].replicas[0].job_id]
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background poll did not resolve pending slot before deadline"
        );
        thread::sleep(Duration::from_millis(15));
    }
    state.functions.shutdown();
}

struct PauseAfterPendingCas {
    inner: Arc<MemoryFunctionBacking>,
    target_pending: Vec<u64>,
    paused_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl FunctionStoreBacking for PauseAfterPendingCas {
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
        self.inner.load_all()
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        self.inner.get(key)
    }

    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError> {
        self.inner.cas(key, expected, new_value)?;
        if let Some(bytes) = new_value
            && let Ok(entry) = decode_entry(bytes)
            && entry
                .revisions
                .get(&1)
                .is_some_and(|r| r.pending_slots == self.target_pending)
        {
            if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }
        Ok(())
    }
}

struct PauseBeforeFirstCas {
    inner: Arc<MemoryFunctionBacking>,
    paused_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl FunctionStoreBacking for PauseBeforeFirstCas {
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
        self.inner.load_all()
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        self.inner.get(key)
    }

    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError> {
        if let Some(tx) = self.paused_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.resume_rx.lock().unwrap().take() {
            let _ = rx.recv();
        }
        self.inner.cas(key, expected, new_value)
    }
}

struct PauseBeforeNthCas {
    inner: Arc<MemoryFunctionBacking>,
    target_cas: usize,
    seen: std::sync::atomic::AtomicUsize,
    paused_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl FunctionStoreBacking for PauseBeforeNthCas {
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
        self.inner.load_all()
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        self.inner.get(key)
    }

    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError> {
        let n = self.seen.fetch_add(1, Ordering::AcqRel) + 1;
        if n == self.target_cas {
            if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }
        self.inner.cas(key, expected, new_value)
    }
}

#[test]
fn release_race_refusal_below_500_leaves_no_untracked_jobs() {
    use crate::router::TenantQuotaMode;
    use crate::tenancy::TenantRecord;
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    let create_body = format!(
        r#"{{"name":"race-4xx","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
    );
    let scale_body = r#"{"tenant_id":1,"name":"race-4xx","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());

    let setup_state = make_test_api_state(log.clone(), shared.clone());
    let resp = dispatch_functions(
        &test_http_req("POST", "/v1/functions", None, &create_body),
        AuthIdentity::Tenant(1),
        &setup_state,
    );
    assert_eq!(resp.status, 201);

    let (a_res_tx, a_res_rx) = mpsc::channel();
    let (a_go_tx, a_go_rx) = mpsc::channel();
    let backing_a = Arc::new(PauseAfterPendingCas {
        inner: Arc::clone(&shared),
        target_pending: vec![0, 1],
        paused_tx: Mutex::new(Some(a_res_tx)),
        resume_rx: Mutex::new(Some(a_go_rx)),
    });
    let state_a = make_test_api_state(log.clone(), backing_a);
    // Disable tenant 1 on front A so A's create is refused with 403 (< 500) before log append.
    let mut disabled = TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard);
    disabled.enabled = false;
    state_a.tenants.create_tenant(disabled).unwrap();

    let (b_cas_tx, b_cas_rx) = mpsc::channel();
    let (b_go_tx, b_go_rx) = mpsc::channel();
    let backing_b = Arc::new(PauseBeforeFirstCas {
        inner: Arc::clone(&shared),
        paused_tx: Mutex::new(Some(b_cas_tx)),
        resume_rx: Mutex::new(Some(b_go_rx)),
    });
    let state_b = make_test_api_state(log.clone(), backing_b);

    let state_a_t = Arc::clone(&state_a);
    let thread_a = thread::spawn(move || {
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
            &state_a_t,
        )
    });
    a_res_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("A reserved [0, 1]");

    let state_b_t = Arc::clone(&state_b);
    let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-4xx"));
    b_cas_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("B created jobs for [0, 1]");
    assert_eq!(live_fn_jobs(&log).len(), 2);

    a_go_tx.send(()).unwrap();
    let resp_a = thread_a.join().unwrap();
    assert_eq!(resp_a.status, 403);
    let after_a = setup_state
        .functions
        .load_entry_fresh(1, "race-4xx")
        .unwrap()
        .unwrap()
        .entry;
    assert!(after_a.revisions[&1].pending_slots.is_empty());
    assert!(after_a.revisions[&1].replicas.is_empty());

    b_go_tx.send(()).unwrap();
    assert!(thread_b.join().unwrap().unwrap().is_some());

    let final_entry = setup_state
        .functions
        .load_entry_fresh(1, "race-4xx")
        .unwrap()
        .unwrap()
        .entry;
    assert!(final_entry.revisions[&1].pending_slots.is_empty());
    let tracked: BTreeSet<JobId> = final_entry.revisions[&1]
        .replicas
        .iter()
        .map(|r| r.job_id)
        .collect();
    let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    assert_eq!(live, tracked, "4xx release race left untracked live jobs");
    assert!(live.is_empty());
}

#[test]
fn release_race_5xx_leaves_no_untracked_jobs() {
    use std::collections::BTreeSet;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    let create_body = format!(
        r#"{{"name":"race-5xx","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
    );
    let scale_body = r#"{"tenant_id":1,"name":"race-5xx","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());

    let setup_state = make_test_api_state(log.clone(), shared.clone());
    let resp = dispatch_functions(
        &test_http_req("POST", "/v1/functions", None, &create_body),
        AuthIdentity::Tenant(1),
        &setup_state,
    );
    assert_eq!(resp.status, 201);

    let drop_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let drop_addr = drop_listener.local_addr().unwrap();
    drop_listener.set_nonblocking(true).unwrap();
    let drop_stop = Arc::new(AtomicBool::new(false));
    let drop_stop_t = Arc::clone(&drop_stop);
    let drop_handle = thread::spawn(move || {
        while !drop_stop_t.load(Ordering::Acquire) {
            match drop_listener.accept() {
                Ok((stream, _)) => drop(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });

    let (a_res_tx, a_res_rx) = mpsc::channel();
    let (a_go_tx, a_go_rx) = mpsc::channel();
    let backing_a = Arc::new(PauseAfterPendingCas {
        inner: Arc::clone(&shared),
        target_pending: vec![0, 1],
        paused_tx: Mutex::new(Some(a_res_tx)),
        resume_rx: Mutex::new(Some(a_go_rx)),
    });
    let state_a =
        make_test_api_state_with_backend(crate::ApiBackend::RemoteLog(drop_addr), backing_a);

    let (b_cas_tx, b_cas_rx) = mpsc::channel();
    let (b_go_tx, b_go_rx) = mpsc::channel();
    let backing_b = Arc::new(PauseBeforeFirstCas {
        inner: Arc::clone(&shared),
        paused_tx: Mutex::new(Some(b_cas_tx)),
        resume_rx: Mutex::new(Some(b_go_rx)),
    });
    let state_b = make_test_api_state(log.clone(), backing_b);

    let state_a_t = Arc::clone(&state_a);
    let thread_a = thread::spawn(move || {
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
            &state_a_t,
        )
    });
    a_res_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("A reserved [0, 1]");

    let state_b_t = Arc::clone(&state_b);
    let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-5xx"));
    b_cas_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("B created jobs for [0, 1]");
    assert_eq!(live_fn_jobs(&log).len(), 2);

    a_go_tx.send(()).unwrap();
    let resp_a = thread_a.join().unwrap();
    assert!(resp_a.status >= 500, "expected 5xx, got {}", resp_a.status);
    let after_a = setup_state
        .functions
        .load_entry_fresh(1, "race-5xx")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(after_a.revisions[&1].pending_slots, vec![0]);
    assert!(after_a.revisions[&1].replicas.is_empty());

    b_go_tx.send(()).unwrap();
    assert!(thread_b.join().unwrap().unwrap().is_some());

    drop_stop.store(true, Ordering::Release);
    let _ = drop_handle.join();

    let final_entry = setup_state
        .functions
        .load_entry_fresh(1, "race-5xx")
        .unwrap()
        .unwrap()
        .entry;
    assert!(final_entry.revisions[&1].pending_slots.is_empty());
    let tracked: BTreeSet<JobId> = final_entry.revisions[&1]
        .replicas
        .iter()
        .map(|r| r.job_id)
        .collect();
    let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    assert_eq!(live, tracked, "5xx release race left untracked live jobs");
    assert_eq!(live.len(), 1);
}

#[test]
fn release_race_skip_limit_leaves_no_untracked_jobs() {
    use rvisor_protocol::{Attempt, ExitReason, ExitRecord, PlacementEpoch};
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    let create_body = format!(
        r#"{{"name":"race-skip","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
    );
    let scale_body = r#"{"tenant_id":1,"name":"race-skip","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());

    let setup_state = make_test_api_state(log.clone(), shared.clone());
    let resp = dispatch_functions(
        &test_http_req("POST", "/v1/functions", None, &create_body),
        AuthIdentity::Tenant(1),
        &setup_state,
    );
    assert_eq!(resp.status, 201);
    let entry = setup_state
        .functions
        .load_entry_fresh(1, "race-skip")
        .unwrap()
        .unwrap()
        .entry;

    for slot in 0..=(MAX_REPLICA_SLOT_SKIPS as u64) {
        let jid = precreate_slot_job(&setup_state, &entry, 1, slot);
        InProcessWorker::place_now(&log, jid);
        log.append_exit(
            rvisor_protocol::LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: jid,
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
        assert_eq!(log.query_job(jid).state, JobState::Exited);
    }
    assert!(live_fn_jobs(&log).is_empty());

    let (a_res_tx, a_res_rx) = mpsc::channel();
    let (a_go_tx, a_go_rx) = mpsc::channel();
    let backing_a = Arc::new(PauseAfterPendingCas {
        inner: Arc::clone(&shared),
        target_pending: vec![8, 9],
        paused_tx: Mutex::new(Some(a_res_tx)),
        resume_rx: Mutex::new(Some(a_go_rx)),
    });
    let state_a = make_test_api_state(log.clone(), backing_a);

    let (b_cas_tx, b_cas_rx) = mpsc::channel();
    let (b_go_tx, b_go_rx) = mpsc::channel();
    let backing_b = Arc::new(PauseBeforeFirstCas {
        inner: Arc::clone(&shared),
        paused_tx: Mutex::new(Some(b_cas_tx)),
        resume_rx: Mutex::new(Some(b_go_rx)),
    });
    let state_b = make_test_api_state(log.clone(), backing_b);

    let state_a_t = Arc::clone(&state_a);
    let thread_a = thread::spawn(move || {
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
            &state_a_t,
        )
    });
    a_res_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("A reserved [8, 9]");

    let state_b_t = Arc::clone(&state_b);
    let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-skip"));
    b_cas_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("B created job for slot 9");
    assert_eq!(live_fn_jobs(&log).len(), 1);

    a_go_tx.send(()).unwrap();
    let resp_a = thread_a.join().unwrap();
    assert_eq!(resp_a.status, 503);
    assert!(
        resp_a
            .extra_headers
            .iter()
            .any(|(name, value)| *name == "Retry-After" && value == "1"),
        "{:?}",
        resp_a.extra_headers
    );
    let body_a = String::from_utf8(resp_a.body).unwrap();
    assert!(
        body_a.contains("replica_spawn_exhausted"),
        "unexpected body: {body_a}"
    );
    let after_a = setup_state
        .functions
        .load_entry_fresh(1, "race-skip")
        .unwrap()
        .unwrap()
        .entry;
    assert!(after_a.revisions[&1].pending_slots.is_empty());
    assert!(after_a.revisions[&1].replicas.is_empty());

    b_go_tx.send(()).unwrap();
    assert!(thread_b.join().unwrap().unwrap().is_some());

    let final_entry = setup_state
        .functions
        .load_entry_fresh(1, "race-skip")
        .unwrap()
        .unwrap()
        .entry;
    assert!(final_entry.revisions[&1].pending_slots.is_empty());
    let tracked: BTreeSet<JobId> = final_entry.revisions[&1]
        .replicas
        .iter()
        .map(|r| r.job_id)
        .collect();
    let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    assert_eq!(
        live, tracked,
        "skip-limit release race left untracked live jobs"
    );
    assert!(live.is_empty());
}

#[test]
fn release_race_failed_orphan_terminate_records_stopping_and_resolve_finishes() {
    use crate::router::TenantQuotaMode;
    use crate::tenancy::TenantRecord;
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    let create_body = format!(
        r#"{{"name":"race-term-fail","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
    );
    let scale_body = r#"{"tenant_id":1,"name":"race-term-fail","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), false);
    let shared = Arc::new(MemoryFunctionBacking::new());

    let setup_state = make_test_api_state(log.clone(), shared.clone());
    let resp = dispatch_functions(
        &test_http_req("POST", "/v1/functions", None, &create_body),
        AuthIdentity::Tenant(1),
        &setup_state,
    );
    assert_eq!(resp.status, 201);

    let (a_res_tx, a_res_rx) = mpsc::channel();
    let (a_go_tx, a_go_rx) = mpsc::channel();
    let backing_a = Arc::new(PauseAfterPendingCas {
        inner: Arc::clone(&shared),
        target_pending: vec![0, 1],
        paused_tx: Mutex::new(Some(a_res_tx)),
        resume_rx: Mutex::new(Some(a_go_rx)),
    });
    let state_a = make_test_api_state(log.clone(), backing_a);
    let mut disabled = TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard);
    disabled.enabled = false;
    state_a.tenants.create_tenant(disabled).unwrap();

    let (b_cas_tx, b_cas_rx) = mpsc::channel();
    let (b_go_tx, b_go_rx) = mpsc::channel();
    let backing_b = Arc::new(PauseBeforeFirstCas {
        inner: Arc::clone(&shared),
        paused_tx: Mutex::new(Some(b_cas_tx)),
        resume_rx: Mutex::new(Some(b_go_rx)),
    });
    let state_b = make_test_api_state(log.clone(), backing_b);

    let state_a_t = Arc::clone(&state_a);
    let thread_a = thread::spawn(move || {
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
            &state_a_t,
        )
    });
    a_res_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("A reserved [0, 1]");

    let state_b_t = Arc::clone(&state_b);
    let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-term-fail"));
    b_cas_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("B created jobs for [0, 1]");
    let created = live_fn_jobs(&log);
    assert_eq!(created.len(), 2);
    for jid in &created {
        InProcessWorker::place_now(&log, *jid);
    }

    a_go_tx.send(()).unwrap();
    let resp_a = thread_a.join().unwrap();
    assert_eq!(resp_a.status, 403);
    let after_a = setup_state
        .functions
        .load_entry_fresh(1, "race-term-fail")
        .unwrap()
        .unwrap()
        .entry;
    assert!(after_a.revisions[&1].pending_slots.is_empty());
    assert!(after_a.revisions[&1].replicas.is_empty());

    // Inject one transient worker terminate failure so the first orphan stop returns Err.
    worker.fail_next_terminates.store(1, Ordering::Release);
    b_go_tx.send(()).unwrap();
    let res_b = thread_b.join().unwrap();

    // The failed orphan stop must be recorded on rev 1 as stopping && !terminate_delivered,
    // while the second orphan (whose terminate succeeded) needs no record.
    let after_b = setup_state
        .functions
        .load_entry_fresh(1, "race-term-fail")
        .unwrap()
        .unwrap()
        .entry;
    assert!(after_b.revisions[&1].pending_slots.is_empty());
    let live_after_b: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    let tracked_after_b: BTreeSet<JobId> = after_b.revisions[&1]
        .replicas
        .iter()
        .map(|r| r.job_id)
        .collect();
    assert_eq!(
        live_after_b, tracked_after_b,
        "failed orphan terminate left untracked live job"
    );
    assert_eq!(after_b.revisions[&1].replicas.len(), 1);
    let recorded = after_b.revisions[&1].replicas[0];
    assert!(recorded.stopping);
    assert!(!recorded.terminate_delivered);
    assert!(res_b.is_err(), "expected transient terminate error from B");
    assert_eq!(worker.fail_next_terminates.load(Ordering::Acquire), 0);

    // One subsequent resolve_intents terminates and removes the recorded stopping orphan.
    let resolved = resolve_intents(&setup_state, 1, "race-term-fail")
        .expect("resolve_intents finishes recorded stopping orphan")
        .expect("entry still present");
    assert!(resolved.entry.revisions[&1].pending_slots.is_empty());
    assert!(resolved.entry.revisions[&1].replicas.is_empty());
    assert!(
        live_fn_jobs(&log).is_empty(),
        "live job remained on log after resolve_intents"
    );
}

#[test]
fn release_race_deleted_entry_retries_orphan_terminate_once() {
    use crate::router::TenantQuotaMode;
    use crate::tenancy::TenantRecord;
    use std::sync::mpsc;

    // Run the release race with the entry deleted before B's cleanup runs.
    let run_deleted_case = |name: &str, fail_count: usize| {
        let create_body = format!(
            r#"{{"name":"{name}","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":802,"min_replicas":0,"max_replicas":4}}"#
        );
        let scale_body = format!(
            r#"{{"tenant_id":1,"name":"{name}","revision":1,"desired_replicas":1,"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}}}"#
        );

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), false);
        let shared = Arc::new(MemoryFunctionBacking::new());

        let setup_state = make_test_api_state(log.clone(), shared.clone());
        let resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        );
        assert_eq!(resp.status, 201);

        let (a_res_tx, a_res_rx) = mpsc::channel();
        let (a_go_tx, a_go_rx) = mpsc::channel();
        let backing_a = Arc::new(PauseAfterPendingCas {
            inner: Arc::clone(&shared),
            target_pending: vec![0],
            paused_tx: Mutex::new(Some(a_res_tx)),
            resume_rx: Mutex::new(Some(a_go_rx)),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);
        let mut disabled = TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard);
        disabled.enabled = false;
        state_a.tenants.create_tenant(disabled).unwrap();

        let (b_cas_tx, b_cas_rx) = mpsc::channel();
        let (b_go_tx, b_go_rx) = mpsc::channel();
        let backing_b = Arc::new(PauseBeforeFirstCas {
            inner: Arc::clone(&shared),
            paused_tx: Mutex::new(Some(b_cas_tx)),
            resume_rx: Mutex::new(Some(b_go_rx)),
        });
        let state_b = make_test_api_state(log.clone(), backing_b);

        let state_a_t = Arc::clone(&state_a);
        let scale_body_t = scale_body.clone();
        let thread_a = thread::spawn(move || {
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_body_t),
                &state_a_t,
            )
        });
        a_res_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("A reserved [0]");

        let state_b_t = Arc::clone(&state_b);
        let name_t = name.to_owned();
        let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, &name_t));
        b_cas_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("B created job for [0]");
        let created = live_fn_jobs(&log);
        assert_eq!(created.len(), 1);
        let orphan_job = created[0];
        InProcessWorker::place_now(&log, orphan_job);

        // A hits 403 and releases [0], then the Function is deleted before B's CAS runs.
        a_go_tx.send(()).unwrap();
        assert_eq!(thread_a.join().unwrap().status, 403);
        let del_resp = dispatch_functions(
            &test_http_req("DELETE", &format!("/v1/functions/{name}"), None, ""),
            AuthIdentity::Tenant(1),
            &setup_state,
        );
        assert_eq!(del_resp.status, 200);
        assert!(
            setup_state
                .functions
                .load_entry_fresh(1, name)
                .unwrap()
                .is_none()
        );

        worker
            .fail_next_terminates
            .store(fail_count, Ordering::Release);
        b_go_tx.send(()).unwrap();
        let res_b = thread_b.join().unwrap().expect("resolve_intents Ok(None)");
        assert!(res_b.is_none());

        let attempts = worker.terminates_received.lock().unwrap().clone();
        let remaining = live_fn_jobs(&log);
        (orphan_job, attempts, remaining)
    };

    // Entry deleted, first terminate fails, retry succeeds: 2 attempts made and nothing left.
    let (job_ok, attempts_ok, remaining_ok) = run_deleted_case("race-del-retry-ok", 1);
    assert_eq!(attempts_ok, vec![job_ok, job_ok]);
    assert!(
        remaining_ok.is_empty(),
        "second terminate attempt should have stopped orphan"
    );

    // Remaining bound: entry deleted and both terminate attempts fail — there is nowhere to
    // record the stop, so the orphan remains live untracked after the second attempt returns.
    let (job_fail, attempts_fail, remaining_fail) = run_deleted_case("race-del-retry-fail", 2);
    assert_eq!(attempts_fail, vec![job_fail, job_fail]);
    assert_eq!(remaining_fail, vec![job_fail]);
}

#[test]
fn retire_current_with_pending_slots_returns_400_without_stopping() {
    use std::collections::BTreeSet;

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), true);
    let backing = Arc::new(MemoryFunctionBacking::new());
    let state = make_test_api_state(log.clone(), backing.clone());

    let mut entry = seed_pending_slot_entry(&backing, 1, "retire-cur", 2, false);
    let raw0 = backing
        .get(&function_store_key(1, "retire-cur"))
        .unwrap()
        .unwrap();
    let rev1 = entry.revisions.get_mut(&1).unwrap();
    rev1.pending_slots = vec![0, 1];
    rev1.next_replica_slot = 2;
    let raw1 = encode_entry(&entry).unwrap();
    backing
        .cas(
            &function_store_key(1, "retire-cur"),
            Some(&raw0),
            Some(&raw1),
        )
        .unwrap();

    let j0 = precreate_slot_job(&state, &entry, 1, 0);
    let j1 = precreate_slot_job(&state, &entry, 1, 1);
    InProcessWorker::place_now(&log, j0);
    InProcessWorker::place_now(&log, j1);

    let resp = dispatch_functions(
        &test_http_req("DELETE", "/v1/functions/retire-cur/revisions/1", None, ""),
        AuthIdentity::Tenant(1),
        &state,
    );
    assert_eq!(resp.status, 400);
    assert!(
        worker.terminates_received.lock().unwrap().is_empty(),
        "retiring current revision must not terminate any replica"
    );
    let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    assert_eq!(live, BTreeSet::from([j0, j1]));
    let stored = state
        .functions
        .load_entry_fresh(1, "retire-cur")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(stored.revisions[&1].pending_slots, vec![0, 1]);
}

#[test]
fn retire_racing_rollback_to_same_revision_never_kills_rollback_replicas() {
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    struct PauseBeforeRev1StoppingCas {
        inner: Arc<MemoryFunctionBacking>,
        paused_tx: Mutex<Option<mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl FunctionStoreBacking for PauseBeforeRev1StoppingCas {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            self.inner.get(key)
        }
        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            if let Some(bytes) = new_value
                && let Ok(entry) = decode_entry(bytes)
                && entry
                    .revisions
                    .get(&1)
                    .is_some_and(|r| r.replicas.iter().any(|rep| rep.stopping))
            {
                if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            self.inner.cas(key, expected, new_value)
        }
    }

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());
    let setup_state = make_test_api_state(log.clone(), shared.clone());

    let create_body = format!(
        r#"{{"name":"retire-rb","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":901,"min_replicas":2,"max_replicas":4}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        )
        .status,
        201
    );
    let patch_body = format!(
        r#"{{"spec_digest":"{}","queue_object_id":902}}"#,
        "bb".repeat(32)
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("PATCH", "/v1/functions/retire-rb", None, &patch_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        )
        .status,
        200
    );

    let (a_paused_tx, a_paused_rx) = mpsc::channel();
    let (a_go_tx, a_go_rx) = mpsc::channel();
    let backing_a = Arc::new(PauseBeforeNthCas {
        inner: Arc::clone(&shared),
        target_cas: 2,
        seen: AtomicUsize::new(0),
        paused_tx: Mutex::new(Some(a_paused_tx)),
        resume_rx: Mutex::new(Some(a_go_rx)),
    });
    let state_a = make_test_api_state(log.clone(), backing_a);
    let state_a_t = Arc::clone(&state_a);
    let rb_thread = thread::spawn(move || {
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/retire-rb/rollback",
                None,
                r#"{"revision":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state_a_t,
        )
    });
    a_paused_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("rollback reached Step (c)");
    assert_eq!(live_fn_jobs(&log).len(), 2);

    let (b_paused_tx, b_paused_rx) = mpsc::channel();
    let (b_go_tx, b_go_rx) = mpsc::channel();
    let backing_b = Arc::new(PauseBeforeRev1StoppingCas {
        inner: Arc::clone(&shared),
        paused_tx: Mutex::new(Some(b_paused_tx)),
        resume_rx: Mutex::new(Some(b_go_rx)),
    });
    let state_b = make_test_api_state(log.clone(), backing_b);
    let retire_thread = thread::spawn(move || {
        let resp = dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/retire-rb/revisions/1", None, ""),
            AuthIdentity::Tenant(1),
            &state_b,
        );
        drop(state_b);
        resp
    });
    let b_hit_stopping_cas = b_paused_rx.recv_timeout(Duration::from_secs(3)).is_ok();

    a_go_tx.send(()).unwrap();
    let rb_resp = rb_thread.join().unwrap();

    let _ = b_go_tx.send(());
    let retire_resp = retire_thread.join().unwrap();

    assert!(
        b_hit_stopping_cas,
        "retire must reach stopping CAS after attach"
    );
    assert_eq!(rb_resp.status, 200);
    assert_eq!(retire_resp.status, 400);
    assert!(
        worker.terminates_received.lock().unwrap().is_empty(),
        "retire racing rollback must not terminate rollback's replicas"
    );
    let final_entry = setup_state
        .functions
        .load_entry_fresh(1, "retire-rb")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(final_entry.current.revision, 1);
    let rev1 = &final_entry.revisions[&1];
    assert!(rev1.pending_slots.is_empty());
    assert_eq!(rev1.replicas.len(), 2);
    assert!(rev1.replicas.iter().all(|r| !r.stopping));
    let tracked: BTreeSet<JobId> = rev1.replicas.iter().map(|r| r.job_id).collect();
    let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    assert_eq!(live, tracked);
}

#[test]
fn rollback_to_draining_revision_with_concurrent_resolve_intents_keeps_both_replicas() {
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());
    let state_b = make_test_api_state(log.clone(), shared.clone());

    // Create rev 1 (desired=0, replicas=[]) and PATCH to rev 2 with min_replicas=2.
    let create_body = format!(
        r#"{{"name":"rb-min2","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":911,"min_replicas":2,"max_replicas":4}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &state_b,
        )
        .status,
        201
    );
    let patch_body = format!(
        r#"{{"spec_digest":"{}","queue_object_id":912}}"#,
        "cc".repeat(32)
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("PATCH", "/v1/functions/rb-min2", None, &patch_body),
            AuthIdentity::Tenant(1),
            &state_b,
        )
        .status,
        200
    );

    let (paused_tx, paused_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    // CAS #1 = Step (a) reservation on A; CAS #2 = Step (c) finalize on A.
    let backing_a = Arc::new(PauseBeforeNthCas {
        inner: Arc::clone(&shared),
        target_cas: 2,
        seen: AtomicUsize::new(0),
        paused_tx: Mutex::new(Some(paused_tx)),
        resume_rx: Mutex::new(Some(go_rx)),
    });
    let state_a = make_test_api_state(log.clone(), backing_a);
    let state_a_t = Arc::clone(&state_a);
    let rb_thread = thread::spawn(move || {
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/rb-min2/rollback",
                None,
                r#"{"revision":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state_a_t,
        )
    });
    paused_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("rollback paused between reservation and final CAS");

    // Reservation must already carry desired_replicas = 2 alongside pending_slots = [0, 1].
    let mid_entry = state_b
        .functions
        .load_entry_fresh(1, "rb-min2")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(mid_entry.revisions[&1].desired_replicas, 2);
    assert_eq!(mid_entry.revisions[&1].pending_slots, vec![0, 1]);
    assert_eq!(live_fn_jobs(&log).len(), 2);

    // Concurrent resolve_intents from process B attaches both replicas and stops nothing.
    let resolved = resolve_intents(&state_b, 1, "rb-min2")
        .expect("resolve_intents succeeds")
        .expect("entry present");
    assert!(resolved.entry.revisions[&1].pending_slots.is_empty());
    assert_eq!(resolved.entry.revisions[&1].replicas.len(), 2);
    assert!(worker.terminates_received.lock().unwrap().is_empty());

    // Resume rollback to completion.
    go_tx.send(()).unwrap();
    let resp = rb_thread.join().unwrap();
    assert_eq!(resp.status, 200);
    assert!(worker.terminates_received.lock().unwrap().is_empty());

    let final_entry = state_b
        .functions
        .load_entry_fresh(1, "rb-min2")
        .unwrap()
        .unwrap()
        .entry;
    assert_eq!(final_entry.current.revision, 1);
    let rev1 = &final_entry.revisions[&1];
    assert_eq!(rev1.desired_replicas, 2);
    assert!(rev1.pending_slots.is_empty());
    assert_eq!(rev1.replicas.len(), 2);
    assert!(rev1.replicas.iter().all(|r| !r.stopping));
    let tracked: BTreeSet<JobId> = rev1.replicas.iter().map(|r| r.job_id).collect();
    let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
    assert_eq!(live, tracked);
}

#[test]
fn delete_interrupted_after_first_cas_finishes_via_poll_shows_desired_zero_and_retries_cleanly() {
    use std::sync::atomic::AtomicBool;

    // Commits the first CAS to `inner` and then simulates an immediate crash/interruption
    // before the handler can send any terminate RPC or Step (c) delete CAS.
    struct CommitFirstCasThenFail {
        inner: Arc<MemoryFunctionBacking>,
        failed_once: AtomicBool,
    }

    impl FunctionStoreBacking for CommitFirstCasThenFail {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            self.inner.get(key)
        }
        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            self.inner.cas(key, expected, new_value)?;
            if !self.failed_once.swap(true, Ordering::AcqRel) {
                return Err(FunctionBackingError::Unavailable(
                    "interrupted right after first CAS".to_owned(),
                ));
            }
            Ok(())
        }
    }

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());
    let state_b = make_test_api_state(log.clone(), shared.clone());

    let create_body = format!(
        r#"{{"name":"del-int","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":921,"min_replicas":0,"max_replicas":4}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &state_b,
        )
        .status,
        201
    );
    let scale_resp = handle_internal_scale_function(
        &test_http_req(
            "POST",
            "/v1/internal/functions/scale",
            None,
            r#"{"tenant_id":1,"name":"del-int","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
        ),
        &state_b,
    );
    assert_eq!(scale_resp.status, 200);
    assert_eq!(live_fn_jobs(&log).len(), 2);

    // Process A starts DELETE and is interrupted right after its first CAS commits.
    let backing_a = Arc::new(CommitFirstCasThenFail {
        inner: Arc::clone(&shared),
        failed_once: AtomicBool::new(false),
    });
    let state_a = make_test_api_state(log.clone(), backing_a);
    let del_a = dispatch_functions(
        &test_http_req("DELETE", "/v1/functions/del-int", None, ""),
        AuthIdentity::Tenant(1),
        &state_a,
    );
    assert_eq!(del_a.status, 503);
    assert!(
        worker.terminates_received.lock().unwrap().is_empty(),
        "interrupted delete must not have sent terminates yet"
    );
    assert_eq!(live_fn_jobs(&log).len(), 2);

    // Process B's background poll finishes the stored stopping marks.
    state_b
        .functions
        .start_poll_loop(Some(Arc::downgrade(&state_b)), Duration::from_millis(20));
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let entry = state_b
            .functions
            .load_entry_fresh(1, "del-int")
            .unwrap()
            .expect("entry remains scaled to zero until repeated DELETE")
            .entry;
        if live_fn_jobs(&log).is_empty() && !entry.has_unresolved_intents() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "second process poll did not finish stops from interrupted delete"
        );
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(worker.terminates_received.lock().unwrap().len(), 2);

    // A GET in between shows the function still exists with desired = 0.
    let get_resp = dispatch_functions(
        &test_http_req("GET", "/v1/functions/del-int", None, ""),
        AuthIdentity::Tenant(1),
        &state_b,
    );
    assert_eq!(get_resp.status, 200);
    let status_resp = dispatch_functions(
        &test_http_req("GET", "/v1/functions/del-int/status", None, ""),
        AuthIdentity::Tenant(1),
        &state_b,
    );
    assert_eq!(status_resp.status, 200);
    let status_json = crate::json::parse_json(std::str::from_utf8(&status_resp.body).unwrap())
        .expect("valid status JSON");
    let revs = status_json
        .as_object()
        .unwrap()
        .get("revisions")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(revs.len(), 1);
    let rev_obj = revs[0].as_object().unwrap();
    assert_eq!(rev_obj.get("desired").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(rev_obj.get("starting").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(rev_obj.get("ready").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(rev_obj.get("stopping").and_then(JsonValue::as_u64), Some(0));

    // Repeated DELETE removes the entry cleanly.
    let del_b = dispatch_functions(
        &test_http_req("DELETE", "/v1/functions/del-int", None, ""),
        AuthIdentity::Tenant(1),
        &state_b,
    );
    assert_eq!(del_b.status, 200);
    assert!(
        state_b
            .functions
            .load_entry_fresh(1, "del-int")
            .unwrap()
            .is_none()
    );
    assert!(live_fn_jobs(&log).is_empty());

    state_b.functions.shutdown();
}
