use std::fs;
use std::io;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    AdmitDecision, Attempt, ExitReason, JobId, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, SpawnBatch, TerminateRequest, WorkerMessage,
};
use rvisor_worker::{JobLifecycleHook, JobSpawnContext};

use crate::harness::{
    HookEvent, RecordingHook, TempDir, accept_and_join, make_spawn_item, make_worker_config,
    recv_worker_msg, send_worker_msg, wait_for_exit_report, wait_for_ready_or_fail, wait_until,
    write_warden_launcher,
};

#[test]
fn lifecycle_hook_runs_before_start_and_commits_on_normal_exit() {
    let tmp = TempDir::new("rvisor-lc-normal");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "primary",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(1, 101);
    let item = make_spawn_item(job_id, 99, 1);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        10,
    );

    let (_, admit) = recv_worker_msg(&mut cp);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.reason, ExitReason::Exited);
    assert_eq!(exit_rec.exit_code, 0);

    // Wait for hook on_exit_committed to be recorded.
    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    // Verify ordering: after_spawn ran strictly BEFORE StartColdBoot arrived at the warden.
    let start_marker = marker_dir.join("start-1-101");
    let start_contents = fs::read_to_string(&start_marker).expect("start marker written");
    assert!(
        start_contents.contains("saw_hook_before_start=true"),
        "expected warden to see after_spawn marker before StartColdBoot, got: {start_contents}"
    );

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    match &recorded[0] {
        HookEvent::AfterSpawn {
            ctx,
            start_marker_existed_before_hook,
            ..
        } => {
            assert!(!start_marker_existed_before_hook);
            assert_eq!(ctx.job_id, job_id);
            assert_eq!(ctx.tenant_id, 99);
            assert_eq!(ctx.attempt, Attempt(1));
            assert_eq!(ctx.epoch, PlacementEpoch(1));
            assert!(ctx.pid > 0);
            assert_eq!(ctx.cpu_millis, 1500);
            assert_eq!(ctx.memory_mib, 128);
            assert_eq!(ctx.runtime, JobRuntime::Rvisor);
            assert!(!ctx.is_prestarted_pool);
        }
        other => panic!("expected AfterSpawn first, got {other:?}"),
    }
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn lifecycle_hook_commits_on_terminate() {
    let tmp = TempDir::new("rvisor-lc-term");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "wait_terminate", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "term",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(2, 202);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 5, 1)],
        }),
        20,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    send_worker_msg(
        &mut cp,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1000,
        }),
        21,
    );

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.reason, ExitReason::Killed);

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(matches!(recorded[0], HookEvent::AfterSpawn { .. }));
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn lifecycle_hook_commits_on_failed_start() {
    let tmp = TempDir::new("rvisor-lc-fail-start");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "fail_start", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "fail_start",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(3, 303);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 7, 1)],
        }),
        30,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Failed { code: 42, .. }));

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(matches!(recorded[0], HookEvent::AfterSpawn { .. }));
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn failing_after_spawn_aborts_before_start_and_runs_lifo_cleanup() {
    let tmp = TempDir::new("rvisor-lc-fail-hook");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook1 = Arc::new(RecordingHook::new(
        "hook1",
        marker_dir.clone(),
        Arc::clone(&events),
    ));
    let hook2 = Arc::new(RecordingHook::failing(
        "hook2",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook1)
        .with_job_lifecycle_hook(hook2);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(4, 404);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 11, 2)],
        }),
        40,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(
        matches!(outcome, ReadyOutcome::Failed { ref message, .. } if message.contains("injected after_spawn failure")),
        "expected ReadyOutcome::Failed from after_spawn, got {outcome:?}"
    );

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
            .count()
            == 2
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    // Critical invariant: StartColdBoot MUST NEVER have been sent to the warden!
    let start_marker = marker_dir.join("start-4-404");
    assert!(
        !start_marker.exists(),
        "warden must never receive StartColdBoot when after_spawn fails"
    );

    // Verify FIFO after_spawn and LIFO on_exit_committed across both hooks.
    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 4);
    assert!(matches!(
        recorded[0],
        HookEvent::AfterSpawn { hook: "hook1", .. }
    ));
    assert!(matches!(
        recorded[1],
        HookEvent::AfterSpawn { hook: "hook2", .. }
    ));
    assert!(matches!(
        recorded[2],
        HookEvent::OnExitCommitted { hook: "hook2", .. }
    ));
    assert!(matches!(
        recorded[3],
        HookEvent::OnExitCommitted { hook: "hook1", .. }
    ));
}

#[test]
fn lifecycle_hook_runs_for_prestarted_pooled_warden_before_start() {
    let tmp = TempDir::new("rvisor-lc-pool");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "pool",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 1)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    // Give the background WardenPool replenisher a brief moment to pre-start 1 idle warden.
    let journal_dir = tmp.0.join("journal");
    assert!(
        wait_until(Duration::from_secs(5), || {
            fs::read_dir(&journal_dir)
                .map(|rd| {
                    rd.flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("p-"))
                })
                .unwrap_or(false)
        }),
        "expected WardenPool to pre-start an idle warden"
    );
    // Wait briefly for the pool replenisher to finish connecting the socket and enqueueing.
    thread::sleep(Duration::from_millis(100));

    let job_id = JobId::new(5, 505);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 77, 1)],
        }),
        50,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.reason, ExitReason::Exited);

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::OnExitCommitted { job_id: j, .. } if *j == job_id))
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let start_contents = fs::read_to_string(marker_dir.join("start-5-505")).unwrap();
    assert!(
        start_contents.contains("saw_hook_before_start=true"),
        "pooled warden must see after_spawn before StartColdBoot: {start_contents}"
    );

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    match &recorded[0] {
        HookEvent::AfterSpawn {
            ctx,
            start_marker_existed_before_hook,
            ..
        } => {
            assert!(!start_marker_existed_before_hook);
            assert_eq!(ctx.job_id, job_id);
            assert!(ctx.pid > 0);
            assert!(
                ctx.is_prestarted_pool,
                "expected pooled warden assignment to set is_prestarted_pool=true"
            );
        }
        other => panic!("expected AfterSpawn, got {other:?}"),
    }
    assert!(matches!(
        recorded[1],
        HookEvent::OnExitCommitted { job_id: j, .. } if j == job_id
    ));
}

#[test]
fn lifecycle_hook_commits_on_self_fence() {
    let tmp = TempDir::new("rvisor-lc-self-fence");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "wait_terminate", &marker_dir);

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "fence",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));

    // Join with a short lease window and ignore LeaseRenewRequest so the worker self-fences.
    cp_listener.set_nonblocking(false).unwrap();
    let (mut cp, _) = cp_listener.accept().unwrap();
    cp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (hdr, msg) = recv_worker_msg(&mut cp);
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut cp,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 800,
            fence_margin_ms: 200,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr.correlation_id,
    );

    let job_id = JobId::new(8, 808);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 21, 3)],
        }),
        80,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));

    // Wait for lease expiry -> self-fence -> kill -> on_exit_committed with exact (job_id, 1, 3).
    assert!(
        wait_until(Duration::from_secs(5), || {
            events.lock().unwrap().iter().any(|e| {
                matches!(
                    e,
                    HookEvent::OnExitCommitted {
                        job_id: j,
                        attempt: 1,
                        epoch: PlacementEpoch(3),
                        ..
                    } if *j == job_id
                )
            })
        }),
        "expected self-fence to trigger on_exit_committed for active job"
    );

    // After self-fence ends all active sandboxes, the worker closes the fenced session
    // and rejoins (#2228). Accept the rejoin with a fresh lease and close that session
    // cleanly so the in-process worker thread exits.
    drop(cp);
    let (mut cp2, _) = cp_listener.accept().unwrap();
    cp2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (hdr2, msg2) = recv_worker_msg(&mut cp2);
    assert!(matches!(msg2, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut cp2,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr2.correlation_id,
    );
    drop(cp2);
    worker.join().unwrap().unwrap();
}

#[test]
fn lifecycle_hook_panic_in_on_exit_committed_is_isolated() {
    let tmp = TempDir::new("rvisor-lc-panic-iso");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    struct PanickingHook;
    impl JobLifecycleHook for PanickingHook {
        fn after_spawn(&self, _ctx: &JobSpawnContext) -> io::Result<()> {
            Ok(())
        }
        fn on_exit_committed(&self, _job_id: JobId, _attempt: u32, _epoch: PlacementEpoch) {
            panic!("intentional test panic in on_exit_committed");
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook1 = Arc::new(RecordingHook::new(
        "hook1",
        marker_dir.clone(),
        Arc::clone(&events),
    ));
    let hook3 = Arc::new(RecordingHook::new(
        "hook3",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_job_lifecycle_hook(hook1)
        .with_job_lifecycle_hook(Arc::new(PanickingHook))
        .with_job_lifecycle_hook(hook3);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(10, 1001);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 3, 2)],
        }),
        90,
    );
    assert!(matches!(
        wait_for_ready_or_fail(&mut cp, job_id),
        ReadyOutcome::Ready { .. }
    ));
    let _ = wait_for_exit_report(&mut cp, job_id);

    assert!(wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, HookEvent::OnExitCommitted { .. }))
            .count()
            == 2
    }));

    drop(cp);
    worker.join().unwrap().unwrap();

    let exit_hooks: Vec<&'static str> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HookEvent::OnExitCommitted {
                hook,
                job_id: j,
                attempt: 1,
                epoch: PlacementEpoch(2),
            } if *j == job_id => Some(*hook),
            _ => None,
        })
        .collect();
    assert_eq!(exit_hooks, vec!["hook3", "hook1"]);
}
