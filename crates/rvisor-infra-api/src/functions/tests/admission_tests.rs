use super::*;

#[test]
fn scale_up_and_rollback_persist_pending_slots_before_creating_log_jobs() {
    use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum OrderEvent {
        CasPendingSlots { rev: u64, slots: Vec<u64> },
        LogCreate { pending_durable_in_backing: bool },
    }

    struct RecordingBacking {
        inner: Arc<MemoryFunctionBacking>,
        events: Arc<Mutex<Vec<OrderEvent>>>,
    }

    impl FunctionStoreBacking for RecordingBacking {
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
                && let Ok(next_entry) = decode_entry(bytes)
            {
                let prev_entry = expected.and_then(|b| decode_entry(b).ok());
                for (&rev_num, rev) in &next_entry.revisions {
                    if !rev.pending_slots.is_empty() {
                        let prev_pending = prev_entry
                            .as_ref()
                            .and_then(|e| e.revisions.get(&rev_num))
                            .map(|r| r.pending_slots.as_slice())
                            .unwrap_or(&[]);
                        if prev_pending != rev.pending_slots.as_slice() {
                            self.events
                                .lock()
                                .unwrap()
                                .push(OrderEvent::CasPendingSlots {
                                    rev: rev_num,
                                    slots: rev.pending_slots.clone(),
                                });
                        }
                    }
                }
            }
            Ok(())
        }
    }

    struct RecordingLogProxy {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl RecordingLogProxy {
        fn start(
            log: rvisor_infra_log::SharedShardLog,
            backing_inner: Arc<MemoryFunctionBacking>,
            key: String,
            events: Arc<Mutex<Vec<OrderEvent>>>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_t = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let mut workers = Vec::new();
                while !stop_t.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let stop_c = Arc::clone(&stop_t);
                            let log_c = log.clone();
                            let backing_c = Arc::clone(&backing_inner);
                            let key_c = key.clone();
                            let events_c = Arc::clone(&events);
                            workers.push(thread::spawn(move || {
                                while !stop_c.load(Ordering::Acquire) {
                                    match read_control_frame(&mut stream) {
                                        Ok((hdr, msg)) => {
                                            if matches!(msg, ControlMessage::AppendCreate { .. }) {
                                                let pending_durable_in_backing = backing_c
                                                    .get(&key_c)
                                                    .ok()
                                                    .flatten()
                                                    .and_then(|b| decode_entry(&b).ok())
                                                    .is_some_and(|e| {
                                                        e.revisions
                                                            .values()
                                                            .any(|r| !r.pending_slots.is_empty())
                                                    });
                                                events_c.lock().unwrap().push(
                                                    OrderEvent::LogCreate {
                                                        pending_durable_in_backing,
                                                    },
                                                );
                                            }
                                            let Ok(reply) = log_c.handle_control_message(msg)
                                            else {
                                                break;
                                            };
                                            if write_control_frame(
                                                &mut stream,
                                                hdr.correlation_id,
                                                &reply,
                                            )
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        Err(rvisor_infra_log::rpc::RpcError::Io(ref e))
                                            if matches!(
                                                e.kind(),
                                                std::io::ErrorKind::WouldBlock
                                                    | std::io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
                for w in workers {
                    let _ = w.join();
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for RecordingLogProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), true);
    let shared = Arc::new(MemoryFunctionBacking::new());
    let events = Arc::new(Mutex::new(Vec::new()));
    let proxy = RecordingLogProxy::start(
        log.clone(),
        Arc::clone(&shared),
        function_store_key(1, "order-fn"),
        Arc::clone(&events),
    );
    let backing = Arc::new(RecordingBacking {
        inner: Arc::clone(&shared),
        events: Arc::clone(&events),
    });
    let state = make_test_api_state_with_backend(crate::ApiBackend::RemoteLog(proxy.addr), backing);

    let create_body = format!(
        r#"{{"name":"order-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":931,"min_replicas":0,"max_replicas":4}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        201
    );

    // 1. Scale-up: CAS adding pending_slots must strictly precede AppendCreate on the log.
    let scale_up = handle_internal_scale_function(
        &test_http_req(
            "POST",
            "/v1/internal/functions/scale",
            None,
            r#"{"tenant_id":1,"name":"order-fn","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
        ),
        &state,
    );
    assert_eq!(scale_up.status, 200);
    {
        let recorded = events.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &[
                OrderEvent::CasPendingSlots {
                    rev: 1,
                    slots: vec![0],
                },
                OrderEvent::LogCreate {
                    pending_durable_in_backing: true,
                },
            ],
            "scale-up must persist pending_slots via CAS before creating log job"
        );
    }

    // 2. Rollback to draining rev 1 with min_replicas = 1: same ordering invariant.
    let patch_body = format!(
        r#"{{"spec_digest":"{}","queue_object_id":932,"min_replicas":1}}"#,
        "dd".repeat(32)
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("PATCH", "/v1/functions/order-fn", None, &patch_body),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        200
    );
    let scale_down = handle_internal_scale_function(
        &test_http_req(
            "POST",
            "/v1/internal/functions/scale",
            None,
            r#"{"tenant_id":1,"name":"order-fn","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":101}}"#,
        ),
        &state,
    );
    assert_eq!(scale_down.status, 200);
    events.lock().unwrap().clear();

    let rb = dispatch_functions(
        &test_http_req(
            "POST",
            "/v1/functions/order-fn/rollback",
            None,
            r#"{"revision":1}"#,
        ),
        AuthIdentity::Tenant(1),
        &state,
    );
    assert_eq!(rb.status, 200);
    {
        let recorded = events.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &[
                OrderEvent::CasPendingSlots {
                    rev: 1,
                    slots: vec![1],
                },
                OrderEvent::LogCreate {
                    pending_durable_in_backing: true,
                },
            ],
            "rollback must persist pending_slots via CAS before creating log job"
        );
    }
}

#[test]
fn admission_hot_path_avoids_store_writes_and_op_lock_on_warm_and_429() {
    use std::sync::atomic::AtomicUsize;

    struct CountingBacking {
        inner: MemoryFunctionBacking,
        cas_writes: Arc<AtomicUsize>,
    }

    impl FunctionStoreBacking for CountingBacking {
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
            self.cas_writes.fetch_add(1, Ordering::AcqRel);
            self.inner.cas(key, expected, new_value)
        }
    }

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), false);
    let cas_writes = Arc::new(AtomicUsize::new(0));
    let backing = Arc::new(CountingBacking {
        inner: MemoryFunctionBacking::new(),
        cas_writes: Arc::clone(&cas_writes),
    });

    let base_ms = 1_700_000_000_000u64;
    let clock = Arc::new(AtomicU64::new(base_ms));
    let clock_fn = Arc::clone(&clock);
    let mut state = Arc::try_unwrap(make_test_api_state(log.clone(), backing))
        .ok()
        .expect("unique test ApiState");
    state.admission_hold = Duration::from_secs(20); // hold / 4 = 5_000 ms
    state.clock = Some(Arc::new(move || clock_fn.load(Ordering::Acquire)));
    let state = Arc::new(state);

    let create_body = format!(
        r#"{{"name":"hot-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":951,"min_replicas":0,"max_replicas":4,"max_queued":20}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        201
    );

    // Scale to 1 ready replica and seed a fresh sample (queued = 4).
    let scale_body = format!(
        r#"{{"tenant_id":1,"name":"hot-fn","revision":1,"desired_replicas":1,"sample":{{"queued":4,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{base_ms}}}}}"#
    );
    assert_eq!(
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_body),
            &state,
        )
        .status,
        200
    );
    let rep = live_fn_jobs(&log)[0];
    InProcessWorker::place_now(&log, rep);

    // Reset write counter and run warm admissions inside hold / 4 (5_000 ms):
    // first warm admission writes the hold; the rest inside hold / 4 make 0 writes.
    cas_writes.store(0, Ordering::Release);
    for step in 0..=10u64 {
        clock.store(base_ms + step * 500, Ordering::Release);
        let resp = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(resp.status, 200);
    }
    assert_eq!(
        cas_writes.load(Ordering::Acquire),
        1,
        "11 warm admissions inside hold/4 must perform exactly 1 store write"
    );

    // 429 queue_full leaves the store write count unchanged (0 writes).
    // Estimated depth is 4 + 11 = 15, max_queued = 20 -> count 6 exceeds cap.
    let writes_before_429 = cas_writes.load(Ordering::Acquire);
    let refused = dispatch_functions(
        &test_http_req(
            "POST",
            "/v1/functions/hot-fn/admissions",
            None,
            r#"{"count":6}"#,
        ),
        AuthIdentity::Tenant(1),
        &state,
    );
    assert_eq!(refused.status, 429);
    assert_eq!(
        cas_writes.load(Ordering::Acquire),
        writes_before_429,
        "429 queue_full must perform 0 store writes"
    );

    // Once the hold would advance by more than hold / 4 (> 5_000 ms), one write refreshes it.
    clock.store(base_ms + 5_001, Ordering::Release);
    let refreshed = dispatch_functions(
        &test_http_req(
            "POST",
            "/v1/functions/hot-fn/admissions",
            None,
            r#"{"count":1}"#,
        ),
        AuthIdentity::Tenant(1),
        &state,
    );
    assert_eq!(refreshed.status, 200);
    assert_eq!(
        cas_writes.load(Ordering::Acquire),
        writes_before_429 + 1,
        "warm admission past hold/4 must refresh the hold with 1 write"
    );

    // Another warm admission inside hold/4 of the refreshed hold writes nothing, and neither
    // warm no-write nor 429 acquires the per-function op lock.
    clock.store(base_ms + 7_000, Ordering::Release);
    let writes_before_lock_test = cas_writes.load(Ordering::Acquire);
    let op_lock = state.functions.lock_function(1, "hot-fn");
    let _held_guard = op_lock.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let state_bg = Arc::clone(&state);
    let bg = thread::spawn(move || {
        let ok = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state_bg,
        );
        let full = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/admissions",
                None,
                r#"{"count":10}"#,
            ),
            AuthIdentity::Tenant(1),
            &state_bg,
        );
        let _ = tx.send((ok.status, full.status));
    });
    let (ok_st, full_st) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("warm no-write and 429 admissions must not block on per-function op lock");
    drop(_held_guard);
    bg.join().unwrap();
    assert_eq!(ok_st, 200);
    assert_eq!(full_st, 429);
    assert_eq!(
        cas_writes.load(Ordering::Acquire),
        writes_before_lock_test,
        "lock-free warm no-write and 429 must perform 0 store writes"
    );

    // Deploy rev 2, reject on rev 2, roll back to rev 1: per-process counters remain in status.
    let patch_body = format!(
        r#"{{"spec_digest":"{}","queue_object_id":952}}"#,
        "cc".repeat(32)
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("PATCH", "/v1/functions/hot-fn", None, &patch_body),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        200
    );
    let scale_v2 = format!(
        r#"{{"tenant_id":1,"name":"hot-fn","revision":2,"desired_replicas":0,"sample":{{"queued":20,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{}}}}}"#,
        base_ms + 7_000
    );
    assert_eq!(
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_v2),
            &state,
        )
        .status,
        200
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/admissions",
                None,
                r#"{"count":3}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        429
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/rollback",
                None,
                r#"{"revision":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        200
    );

    let st_resp = dispatch_functions(
        &test_http_req("GET", "/v1/functions/hot-fn/status", None, ""),
        AuthIdentity::Tenant(1),
        &state,
    );
    assert_eq!(st_resp.status, 200);
    let st_json = crate::json::parse_json(std::str::from_utf8(&st_resp.body).unwrap()).unwrap();
    let revs = st_json
        .as_object()
        .unwrap()
        .get("revisions")
        .unwrap()
        .as_array()
        .unwrap();
    let rev1 = revs
        .iter()
        .find(|r| {
            r.as_object()
                .unwrap()
                .get("revision")
                .and_then(JsonValue::as_u64)
                == Some(1)
        })
        .unwrap()
        .as_object()
        .unwrap();
    let rev2 = revs
        .iter()
        .find(|r| {
            r.as_object()
                .unwrap()
                .get("revision")
                .and_then(JsonValue::as_u64)
                == Some(2)
        })
        .unwrap()
        .as_object()
        .unwrap();
    // rev1: 11 + 1 + 1 = 13 accepted; 6 + 10 = 16 rejected. rev2: 0 accepted; 3 rejected.
    assert_eq!(rev1.get("accepted").and_then(JsonValue::as_u64), Some(13));
    assert_eq!(rev1.get("rejected").and_then(JsonValue::as_u64), Some(16));
    assert_eq!(rev2.get("accepted").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(rev2.get("rejected").and_then(JsonValue::as_u64), Some(3));
}

#[test]
fn later_sync_skips_undecodable_v1_entry_logs_once_loads_others_and_answers_non_retryable_error() {
    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let backing = Arc::new(MemoryFunctionBacking::new());
    let state = make_test_api_state(log, backing.clone());

    // Create one valid function first.
    let create_good =
        format!(r#"{{"name":"good-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":961}}"#);
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_good),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        201
    );

    // Inject a forged v1 entry alongside a second valid v2 entry directly into the backing.
    let good_raw = backing.get("1/good-fn").unwrap().unwrap();
    let mut v1_raw = good_raw.clone();
    v1_raw[4..6].copy_from_slice(&1u16.to_le_bytes());
    backing
        .cas("1/bad-v1-fn", None, Some(&v1_raw))
        .expect("insert v1 entry");

    let mut good2_entry = decode_entry(&good_raw).unwrap();
    good2_entry.current.name = "good-fn-2".to_owned();
    good2_entry.current.queue_object_id = 962;
    good2_entry
        .revisions
        .get_mut(&1)
        .unwrap()
        .meta
        .queue_object_id = 962;
    let good2_raw = encode_entry(&good2_entry).unwrap();
    backing
        .cas("1/good-fn-2", None, Some(&good2_raw))
        .expect("insert second v2 entry");

    // Poll multiple times: sync must succeed (not degraded), skip the v1 key, log once, and load others.
    for _ in 0..3 {
        assert!(
            state.functions.poll_now(),
            "later sync with an undecodable entry must still succeed for other entries"
        );
    }
    assert_eq!(
        state.functions.undecodable_log_count(),
        1,
        "undecodable entry must be logged once per key, not once per sync"
    );
    assert!(
        state.functions.stale_cache_age_ms().is_none(),
        "reachable store with an undecodable entry must not degrade the cache"
    );

    // Other entries load and serve 200 without cache-age header.
    let get_good2 = dispatch_functions(
        &test_http_req("GET", "/v1/functions/good-fn-2", None, ""),
        AuthIdentity::Tenant(1),
        &state,
    );
    assert_eq!(get_good2.status, 200);
    assert!(
        !get_good2
            .extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(FUNCTION_CACHE_AGE_HEADER)),
        "healthy cache must not attach cache-age header"
    );

    // Every request for the undecodable function answers a non-retryable 500 naming the cause
    // (not 503 function_store_unavailable, no Retry-After header).
    let responses = [
        (
            "GET",
            dispatch_functions(
                &test_http_req("GET", "/v1/functions/bad-v1-fn", None, ""),
                AuthIdentity::Tenant(1),
                &state,
            ),
        ),
        (
            "GET /status",
            dispatch_functions(
                &test_http_req("GET", "/v1/functions/bad-v1-fn/status", None, ""),
                AuthIdentity::Tenant(1),
                &state,
            ),
        ),
        (
            "POST /admissions",
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/bad-v1-fn/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            ),
        ),
        (
            "PATCH",
            dispatch_functions(
                &test_http_req(
                    "PATCH",
                    "/v1/functions/bad-v1-fn",
                    None,
                    r#"{"min_replicas":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            ),
        ),
        (
            "POST /scale",
            handle_internal_scale_function(
                &test_http_req(
                    "POST",
                    "/v1/internal/functions/scale",
                    None,
                    r#"{"tenant_id":1,"name":"bad-v1-fn","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
                ),
                &state,
            ),
        ),
    ];
    for (label, resp) in responses {
        let body = String::from_utf8_lossy(&resp.body);
        assert_eq!(
            resp.status, 500,
            "{label} on undecodable v1 entry must return non-retryable 500, got {}: {body}",
            resp.status
        );
        assert!(
            !resp
                .extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("retry-after")),
            "{label} must not attach Retry-After on non-retryable decode error"
        );
        assert!(
            !body.contains("function_store_unavailable"),
            "{label} must not report function_store_unavailable: {body}"
        );
        assert!(
            body.contains("1/bad-v1-fn"),
            "{label} must name undecodable key `1/bad-v1-fn`: {body}"
        );
        assert!(
            body.contains("version 1"),
            "{label} must name version found (1): {body}"
        );
    }
    assert!(state.functions.poll_now());
    assert_eq!(
        state.functions.undecodable_log_count(),
        1,
        "repeated requests and syncs must keep a single log line per undecodable key"
    );

    // Cross-tenant lookup still returns 404 (no existence oracle).
    let other_tenant = dispatch_functions(
        &test_http_req("GET", "/v1/functions/bad-v1-fn", None, ""),
        AuthIdentity::Tenant(2),
        &state,
    );
    assert_eq!(other_tenant.status, 404);
}

struct FastAdmissionHookGuard;

impl FastAdmissionHookGuard {
    fn install(hook: FastAdmissionHook) -> Self {
        FAST_ADMISSION_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(hook);
        });
        Self
    }
}

impl Drop for FastAdmissionHookGuard {
    fn drop(&mut self) {
        FAST_ADMISSION_HOOK.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[test]
fn warm_and_fast_429_admissions_revalidate_cache_before_recording() {
    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let worker = InProcessWorker::start(log.clone(), false);
    let backing = Arc::new(MemoryFunctionBacking::new());
    let base_ms = 1_700_000_000_000u64;
    let clock = Arc::new(AtomicU64::new(base_ms));
    let clock_fn = Arc::clone(&clock);
    let mut state = Arc::try_unwrap(make_test_api_state(log.clone(), backing))
        .ok()
        .expect("unique test ApiState");
    state.admission_hold = Duration::from_secs(20); // hold / 4 = 5_000 ms
    state.clock = Some(Arc::new(move || clock_fn.load(Ordering::Acquire)));
    let state = Arc::new(state);

    // Helper: create a function, scale rev 1 to 1 ready replica, and run one warm admission
    // to populate the hold so the next admission inside hold/4 hits the lock-free warm path.
    let setup_warm_fn = |name: &str, queue_id: u64| {
        let create_body = format!(
            r#"{{"name":"{name}","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":{queue_id},"min_replicas":0,"max_replicas":4}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            201
        );
        let before_jobs: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        let scale_body = format!(
            r#"{{"tenant_id":1,"name":"{name}","revision":1,"desired_replicas":1,"sample":{{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{base_ms}}}}}"#
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_body),
                &state,
            )
            .status,
            200
        );
        let new_job = live_fn_jobs(&log)
            .into_iter()
            .find(|id| !before_jobs.contains(id))
            .expect("spawned replica");
        InProcessWorker::place_now(&log, new_job);
        clock.store(base_ms, Ordering::Release);
        let warm_seed = dispatch_functions(
            &test_http_req(
                "POST",
                &format!("/v1/functions/{name}/admissions"),
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(warm_seed.status, 200);
        assert!(state.functions.has_admission_counter(1, name, 1));
        new_job
    };

    // Case 1: DELETE /v1/functions/<name> completes between replica query and warm re-validation.
    setup_warm_fn("race-del", 971);
    clock.store(base_ms + 500, Ordering::Release);
    {
        let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_ran_c = Arc::clone(&hook_ran);
        let state_c = Arc::clone(&state);
        let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
            if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                hook_ran_c.store(true, Ordering::Release);
                let del = dispatch_functions(
                    &test_http_req("DELETE", "/v1/functions/race-del", None, ""),
                    AuthIdentity::Tenant(1),
                    &state_c,
                );
                assert_eq!(del.status, 200);
                assert!(!state_c.functions.has_any_admission_counter(1, "race-del"));
            }
        }));
        let resp = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/race-del/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert!(hook_ran.load(Ordering::Acquire), "warm hook must run");
        assert_eq!(
            resp.status,
            404,
            "warm admission racing delete must answer 404, got {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        );
    }
    assert!(
        !state.functions.has_any_admission_counter(1, "race-del"),
        "deleted function must not have resurrected admission counters"
    );
    assert!(
        !state.functions.has_any_last_sample(1, "race-del"),
        "deleted function must not retain last_samples"
    );

    // Case 2: PATCH to rev 2 + DELETE /revisions/1 completes between replica query and re-validation.
    setup_warm_fn("race-retire", 972);
    clock.store(base_ms + 500, Ordering::Release);
    {
        let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_ran_c = Arc::clone(&hook_ran);
        let state_c = Arc::clone(&state);
        let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
            if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                hook_ran_c.store(true, Ordering::Release);
                let patch_body = format!(
                    r#"{{"spec_digest":"{}","queue_object_id":973}}"#,
                    "dd".repeat(32)
                );
                assert_eq!(
                    dispatch_functions(
                        &test_http_req("PATCH", "/v1/functions/race-retire", None, &patch_body,),
                        AuthIdentity::Tenant(1),
                        &state_c,
                    )
                    .status,
                    200
                );
                assert_eq!(
                    dispatch_functions(
                        &test_http_req(
                            "DELETE",
                            "/v1/functions/race-retire/revisions/1",
                            None,
                            "",
                        ),
                        AuthIdentity::Tenant(1),
                        &state_c,
                    )
                    .status,
                    200
                );
                assert!(!state_c.functions.has_admission_counter(1, "race-retire", 1));
            }
        }));
        let resp = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/race-retire/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert!(hook_ran.load(Ordering::Acquire), "warm hook must run");
        assert_eq!(resp.status, 200);
        let json = crate::json::parse_json(std::str::from_utf8(&resp.body).unwrap()).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.get("revision").and_then(JsonValue::as_u64),
            Some(2),
            "admission racing rev-1 retirement must fall through to current rev 2: {:?}",
            String::from_utf8_lossy(&resp.body)
        );
        assert_eq!(
            obj.get("queue_object_id").and_then(JsonValue::as_u64),
            Some(973)
        );
        assert_eq!(
            obj.get("ready_replicas").and_then(JsonValue::as_u64),
            Some(0)
        );
        assert_eq!(
            obj.get("starting_replicas").and_then(JsonValue::as_u64),
            Some(1)
        );
    }
    assert!(
        !state.functions.has_admission_counter(1, "race-retire", 1),
        "retired revision 1 must not have resurrected admission counters"
    );
    assert_eq!(
        state.functions.get_admission_counters(1, "race-retire", 2),
        (1, 0)
    );

    // Case 3: Fast-path 429 racing local DELETE must not record `rejected` or answer 429.
    let create_429 = format!(
        r#"{{"name":"race-429","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":974,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_429),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        201
    );
    clock.store(base_ms, Ordering::Release);
    let scale_429 = format!(
        r#"{{"tenant_id":1,"name":"race-429","revision":1,"desired_replicas":0,"sample":{{"queued":5,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{base_ms}}}}}"#
    );
    assert_eq!(
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_429),
            &state,
        )
        .status,
        200
    );
    {
        let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_ran_c = Arc::clone(&hook_ran);
        let state_c = Arc::clone(&state);
        let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
            if point == FastAdmissionHookPoint::BeforeFastReject {
                hook_ran_c.store(true, Ordering::Release);
                assert_eq!(
                    dispatch_functions(
                        &test_http_req("DELETE", "/v1/functions/race-429", None, ""),
                        AuthIdentity::Tenant(1),
                        &state_c,
                    )
                    .status,
                    200
                );
            }
        }));
        let resp = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/race-429/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert!(hook_ran.load(Ordering::Acquire), "fast-429 hook must run");
        assert_eq!(
            resp.status,
            404,
            "fast-path 429 racing delete must answer 404, got {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        );
    }
    assert!(
        !state.functions.has_any_admission_counter(1, "race-429"),
        "fast-path 429 for deleted function must record nothing in rejected"
    );

    // Case 4: DELETE + re-CREATE of the same name (new generation) between query and re-validation.
    setup_warm_fn("race-recreate", 975);
    clock.store(base_ms + 500, Ordering::Release);
    {
        let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_ran_c = Arc::clone(&hook_ran);
        let state_c = Arc::clone(&state);
        let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
            if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                hook_ran_c.store(true, Ordering::Release);
                assert_eq!(
                    dispatch_functions(
                        &test_http_req("DELETE", "/v1/functions/race-recreate", None, ""),
                        AuthIdentity::Tenant(1),
                        &state_c,
                    )
                    .status,
                    200
                );
                let recreate = format!(
                    r#"{{"name":"race-recreate","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":976,"min_replicas":0,"max_replicas":4}}"#
                );
                assert_eq!(
                    dispatch_functions(
                        &test_http_req("POST", "/v1/functions", None, &recreate),
                        AuthIdentity::Tenant(1),
                        &state_c,
                    )
                    .status,
                    201
                );
            }
        }));
        let resp = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/race-recreate/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert!(hook_ran.load(Ordering::Acquire), "recreate hook must run");
        assert_eq!(resp.status, 200);
        let json = crate::json::parse_json(std::str::from_utf8(&resp.body).unwrap()).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.get("queue_object_id").and_then(JsonValue::as_u64),
            Some(976),
            "admission racing delete+recreate must serve the new generation"
        );
        assert_eq!(
            obj.get("ready_replicas").and_then(JsonValue::as_u64),
            Some(0)
        );
        assert_eq!(
            obj.get("starting_replicas").and_then(JsonValue::as_u64),
            Some(1)
        );
    }

    // Case 5: Replica marked stopping (still running on log) between query and re-validation.
    setup_warm_fn("race-stopping", 977);
    // Step past hold expiry so scale(desired=0) marks the replica stopping.
    // Fail the first terminate so the replica remains tracked with stopping=true and still live on log.
    clock.store(base_ms + 30_000, Ordering::Release);
    // First refresh hold via warm admission at t = base_ms + 30_000, then test stopping with
    // a second admission at base_ms + 30_500 where the hook advances clock past hold and scales to 0.
    assert_eq!(
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/race-stopping/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        )
        .status,
        200
    );
    clock.store(base_ms + 30_500, Ordering::Release);
    {
        let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_ran_c = Arc::clone(&hook_ran);
        let state_c = Arc::clone(&state);
        let clock_c = Arc::clone(&clock);
        let fail_next = Arc::clone(&worker.fail_next_terminates);
        let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
            if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                hook_ran_c.store(true, Ordering::Release);
                // Advance past hold so scale(desired=0) is not held and marks replica stopping.
                clock_c.store(base_ms + 60_000, Ordering::Release);
                fail_next.store(1, Ordering::Release);
                let scale_down = format!(
                    r#"{{"tenant_id":1,"name":"race-stopping","revision":1,"desired_replicas":0,"sample":{{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{}}}}}"#,
                    base_ms + 60_000
                );
                let sc = handle_internal_scale_function(
                    &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_down),
                    &state_c,
                );
                // Terminate delivery failed once (502), leaving the replica marked stopping=true in cache.
                assert_eq!(sc.status, 502);
            }
        }));
        let resp = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/race-stopping/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert!(hook_ran.load(Ordering::Acquire), "stopping hook must run");
        assert_eq!(resp.status, 200);
        let json = crate::json::parse_json(std::str::from_utf8(&resp.body).unwrap()).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.get("ready_replicas").and_then(JsonValue::as_u64),
            Some(0),
            "admission must not report a stopping replica as ready"
        );
        assert_eq!(
            obj.get("starting_replicas").and_then(JsonValue::as_u64),
            Some(1),
            "admission must fall through and start a replacement replica"
        );
    }
}

#[test]
fn in_memory_maps_prune_on_sync_after_remote_delete_and_retire() {
    use std::sync::atomic::AtomicBool;

    struct ToggleLoadBacking {
        inner: Arc<MemoryFunctionBacking>,
        fail_load_all: Arc<AtomicBool>,
    }

    impl FunctionStoreBacking for ToggleLoadBacking {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            if self.fail_load_all.load(Ordering::Acquire) {
                return Err(FunctionBackingError::Unavailable("injected outage".into()));
            }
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
            self.inner.cas(key, expected, new_value)
        }
    }

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), false);
    let shared = Arc::new(MemoryFunctionBacking::new());
    let fail_load_a = Arc::new(AtomicBool::new(false));
    let backing_a = Arc::new(ToggleLoadBacking {
        inner: Arc::clone(&shared),
        fail_load_all: Arc::clone(&fail_load_a),
    });
    let front_a = make_test_api_state(log.clone(), backing_a);
    let front_b = make_test_api_state(log.clone(), shared);

    // Create two functions on front A, scale + admit both so front A populates
    // `last_samples` and `admission_counters`.
    for (name, queue_id) in [("gone-fn", 981u64), ("keep-fn", 982u64)] {
        let create = format!(
            r#"{{"name":"{name}","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":{queue_id},"min_replicas":0,"max_replicas":4}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            201
        );
        let before_jobs: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        let scale = format!(
            r#"{{"tenant_id":1,"name":"{name}","revision":1,"desired_replicas":1,"sample":{{"queued":2,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1000}}}}"#
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale),
                &front_a,
            )
            .status,
            200
        );
        let job = live_fn_jobs(&log)
            .into_iter()
            .find(|id| !before_jobs.contains(id))
            .expect("spawned replica");
        InProcessWorker::place_now(&log, job);
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    &format!("/v1/functions/{name}/admissions"),
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            200
        );
        assert!(front_a.functions.has_admission_counter(1, name, 1));
        assert!(front_a.functions.has_last_sample(1, name, 1));
    }

    // Delete `gone-fn` on front B, then sync front A: front A drops `gone-fn` from both maps
    // while keeping `keep-fn`.
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/gone-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        200
    );
    assert!(front_a.functions.poll_now());
    assert!(
        !front_a.functions.has_any_admission_counter(1, "gone-fn"),
        "sync after remote delete must prune admission_counters"
    );
    assert!(
        !front_a.functions.has_any_last_sample(1, "gone-fn"),
        "sync after remote delete must prune last_samples"
    );
    assert!(front_a.functions.has_admission_counter(1, "keep-fn", 1));
    assert!(front_a.functions.has_last_sample(1, "keep-fn", 1));

    // Deploy rev 2 on front B, record sample + admission on rev 2 on front A, then retire
    // rev 1 on front B and sync front A: rev 1 is pruned while rev 2 stays.
    let patch_v2 = format!(
        r#"{{"spec_digest":"{}","queue_object_id":983}}"#,
        "ee".repeat(32)
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("PATCH", "/v1/functions/keep-fn", None, &patch_v2),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        200
    );
    let scale_v2 = r#"{"tenant_id":1,"name":"keep-fn","revision":2,"desired_replicas":0,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":5,"sampled_at_unix_ms":2000}}"#;
    assert_eq!(
        handle_internal_scale_function(
            &test_http_req("POST", "/v1/internal/functions/scale", None, scale_v2),
            &front_a,
        )
        .status,
        200
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/keep-fn/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        200
    );
    assert!(front_a.functions.has_admission_counter(1, "keep-fn", 2));
    assert!(front_a.functions.has_last_sample(1, "keep-fn", 2));

    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/keep-fn/revisions/1", None, ""),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        200
    );
    assert!(front_a.functions.poll_now());
    assert!(
        !front_a.functions.has_admission_counter(1, "keep-fn", 1),
        "sync after remote retire must prune retired revision's admission_counters"
    );
    assert!(
        !front_a.functions.has_last_sample(1, "keep-fn", 1),
        "sync after remote retire must prune retired revision's last_samples"
    );
    assert!(front_a.functions.has_admission_counter(1, "keep-fn", 2));
    assert!(front_a.functions.has_last_sample(1, "keep-fn", 2));

    // A degraded sync (backing unreachable) must NOT prune live entries.
    fail_load_a.store(true, Ordering::Release);
    assert!(!front_a.functions.poll_now());
    assert!(front_a.functions.has_admission_counter(1, "keep-fn", 2));
    assert!(front_a.functions.has_last_sample(1, "keep-fn", 2));
}

#[test]
fn recreating_deleted_function_starts_with_zero_counters_and_no_sample() {
    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let _worker = InProcessWorker::start(log.clone(), false);
    let shared = Arc::new(MemoryFunctionBacking::new());
    let base_ms = 1_700_000_000_000u64;
    let clock = Arc::new(AtomicU64::new(base_ms));

    let make_front = || {
        let clock_fn = Arc::clone(&clock);
        let mut st = Arc::try_unwrap(make_test_api_state(log.clone(), shared.clone()))
            .ok()
            .expect("unique test ApiState");
        st.clock = Some(Arc::new(move || clock_fn.load(Ordering::Acquire)));
        Arc::new(st)
    };
    let front_a = make_front();
    let front_b = make_front();

    let seed_counters_and_sample = |front: &ApiState, queue_id: u64| {
        let create = format!(
            r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":{queue_id},"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create),
                AuthIdentity::Tenant(1),
                front,
            )
            .status,
            201
        );
        let scale_full = format!(
            r#"{{"tenant_id":1,"name":"reborn-fn","revision":1,"desired_replicas":0,"sample":{{"queued":5,"in_flight":1,"oldest_queued_age_ms":50,"sampled_at_unix_ms":{base_ms}}}}}"#
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_full),
                front,
            )
            .status,
            200
        );
        // Trigger 1 rejection (429), then lower sample and trigger 1 acceptance (200).
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/reborn-fn/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                front,
            )
            .status,
            429
        );
        let scale_room = format!(
            r#"{{"tenant_id":1,"name":"reborn-fn","revision":1,"desired_replicas":0,"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":{base_ms}}}}}"#
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_room),
                front,
            )
            .status,
            200
        );
        let before_jobs: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/reborn-fn/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                front,
            )
            .status,
            200
        );
        let job = live_fn_jobs(&log)
            .into_iter()
            .find(|id| !before_jobs.contains(id))
            .expect("spawned replica");
        InProcessWorker::place_now(&log, job);
        assert_eq!(
            front.functions.get_admission_counters(1, "reborn-fn", 1),
            (1, 1)
        );
        assert!(front.functions.has_last_sample(1, "reborn-fn", 1));
    };

    let assert_status_clean = |front: &ApiState, label: &str| {
        let st_resp = dispatch_functions(
            &test_http_req("GET", "/v1/functions/reborn-fn/status", None, ""),
            AuthIdentity::Tenant(1),
            front,
        );
        assert_eq!(st_resp.status, 200, "{label}: status must succeed");
        let json = crate::json::parse_json(std::str::from_utf8(&st_resp.body).unwrap()).unwrap();
        let rev1 = json
            .as_object()
            .unwrap()
            .get("revisions")
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_object()
            .unwrap();
        assert_eq!(
            rev1.get("accepted").and_then(JsonValue::as_u64),
            Some(0),
            "{label}: recreated function must start with accepted=0"
        );
        assert_eq!(
            rev1.get("rejected").and_then(JsonValue::as_u64),
            Some(0),
            "{label}: recreated function must start with rejected=0"
        );
        assert_eq!(
            rev1.get("queued"),
            Some(&JsonValue::Null),
            "{label}: recreated function must start with no sample"
        );
        assert_eq!(rev1.get("sampled_at_unix_ms"), Some(&JsonValue::Null));
        assert!(!front.functions.has_any_admission_counter(1, "reborn-fn"));
        assert!(!front.functions.has_any_last_sample(1, "reborn-fn"));
    };

    // Case 1: Deleted on front B, recreated with same name on front A without syncing A first.
    seed_counters_and_sample(&front_a, 984);
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        200
    );
    // Front A has not synced yet, so stale entries are still in memory until `create_entry`.
    assert!(front_a.functions.has_any_admission_counter(1, "reborn-fn"));
    assert!(front_a.functions.has_any_last_sample(1, "reborn-fn"));
    let recreate_a = format!(
        r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":985,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &recreate_a),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        201
    );
    assert_status_clean(&front_a, "remote delete + local recreate");

    // Case 2: Deleted on front A and recreated on front A.
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        200
    );
    seed_counters_and_sample(&front_a, 986);
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        200
    );
    let recreate_local = format!(
        r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":987,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &recreate_local),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        201
    );
    assert_status_clean(&front_a, "local delete + local recreate");

    // Case 3: Deleted and recreated on front B between two syncs of front A.
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        200
    );
    seed_counters_and_sample(&front_a, 988);
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        200
    );
    let recreate_b = format!(
        r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":989,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &recreate_b),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        201
    );
    assert!(front_a.functions.poll_now());
    assert_status_clean(&front_a, "remote delete + remote recreate + sync");

    // Case 4: Deleted and recreated on front B; front A's first sight of the new function is
    // an admission's single-key read, before any full sync. The old queue's sample (depth 2
    // against `max_queued` 5) must not be held against the new, empty queue.
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_a,
        )
        .status,
        200
    );
    seed_counters_and_sample(&front_a, 990);
    assert_eq!(
        dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        200
    );
    let recreate_b = format!(
        r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":991,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
    );
    assert_eq!(
        dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &recreate_b),
            AuthIdentity::Tenant(1),
            &front_b,
        )
        .status,
        201
    );
    let admit = |front: &ApiState| {
        dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/reborn-fn/admissions",
                None,
                r#"{"count":5}"#,
            ),
            AuthIdentity::Tenant(1),
            front,
        )
    };
    let resp = admit(&front_a);
    assert_eq!(
        resp.status,
        200,
        "first admission on the recreated function: {}",
        String::from_utf8_lossy(&resp.body)
    );
    assert_eq!(
        front_a.functions.get_admission_counters(1, "reborn-fn", 1),
        (5, 0)
    );
    assert!(!front_a.functions.has_any_last_sample(1, "reborn-fn"));
    // The full sync sees the same incarnation on both sides and keeps its counters.
    assert!(front_a.functions.poll_now());
    assert_eq!(
        front_a.functions.get_admission_counters(1, "reborn-fn", 1),
        (5, 0)
    );
}
