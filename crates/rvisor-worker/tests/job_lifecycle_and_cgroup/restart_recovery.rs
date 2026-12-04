use std::fs;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    Attempt, BlobId, ExitReason, ExitRecord, JobId, JobLimits, JobRuntime, LeaderTerm,
    PlacementEpoch, RECORD_VERSION,
};
use rvisor_worker::job_cgroup_dir_name;
use rvisor_worker::journal::{ActiveSandboxRecord, ExitOutboxRecord, JournalData, JournalStore};

use crate::harness::{
    HookEvent, RecordingHook, TempDir, accept_and_join, make_worker_config, now_unix_ms,
    wait_for_exit_report, wait_until, write_warden_launcher,
};

#[test]
fn restart_removes_job_dir_for_committed_exit() {
    let tmp = TempDir::new("rvisor-outbox");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(
        listener.local_addr().unwrap(),
        &tmp.0,
        tmp.0.join("unused"),
        0,
    );
    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(11, 1101),
        worker_id: 7,
        attempt: Attempt(2),
        epoch: PlacementEpoch(3),
        reason: ExitReason::Exited,
        exit_code: 42,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    JournalStore::open(cfg.journal_dir.clone())
        .unwrap()
        .save(&JournalData {
            exit_outbox: vec![ExitOutboxRecord {
                record,
                result: BlobId::ZERO,
            }],
            ..Default::default()
        })
        .unwrap();
    let dir = cfg.journal_dir.join("s-b-44d-2-3.d");
    let sibling = cfg.journal_dir.join("s-b-44d-2-4.d");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&sibling).unwrap();
    fs::write(dir.join("upper.ext4"), b"disk").unwrap();

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&listener);
    let reported = wait_for_exit_report(&mut cp, record.job_id);
    drop(cp);
    assert!(wait_until(Duration::from_secs(10), || worker.is_finished()));
    worker.join().unwrap().unwrap();
    assert_eq!(reported, record);
    assert!(!dir.exists());
    assert!(!sibling.exists());
}

#[test]
fn restart_recovered_exit_cleans_up_exact_stale_cgroup_dir() {
    let tmp = TempDir::new("rvisor-lc-restart-cg");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    let mock_cg = tmp.0.join("mock-cg");
    fs::create_dir_all(&mock_cg).unwrap();
    fs::write(mock_cg.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.procs"), "").unwrap();

    let job_id = JobId::new(11, 1101);
    let recovered_attempt = Attempt(2);
    let recovered_epoch = PlacementEpoch(3);

    // Pre-create stale cgroup dir for the exact recovered placement AND a sibling epoch dir
    // that must remain untouched.
    let stale_dir = mock_cg.join(job_cgroup_dir_name(
        job_id,
        recovered_attempt.0,
        recovered_epoch,
    ));
    let sibling_dir = mock_cg.join(job_cgroup_dir_name(
        job_id,
        recovered_attempt.0,
        PlacementEpoch(4),
    ));
    fs::create_dir_all(&stale_dir).unwrap();
    fs::write(stale_dir.join("cgroup.procs"), "").unwrap();
    fs::create_dir_all(&sibling_dir).unwrap();
    fs::write(sibling_dir.join("cgroup.procs"), "").unwrap();

    // Persist an active job in the worker journal whose socket & exit journal are gone
    // (so restart recovery produces a RecoveredExit for (job_id, Attempt(2), PlacementEpoch(3))).
    let journal_dir = tmp.0.join("journal");
    JournalStore::open(journal_dir.clone())
        .unwrap()
        .save(&JournalData {
            highest_leader_term: LeaderTerm(1),
            tombstones: Vec::new(),
            active_jobs: vec![ActiveSandboxRecord {
                job_id,
                request_id: [0x99; 16],
                attempt: recovered_attempt,
                epoch: recovered_epoch,
                worker_id: 7,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 64,
                },
                deadline_unix_ms: now_unix_ms() + 60_000,
                control_socket_path: journal_dir.join("missing.sock"),
                exit_journal_path: journal_dir.join("missing.exit"),
                runtime: JobRuntime::Rvisor,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            }],
            completed_requests: Vec::new(),
            exit_outbox: Vec::new(),
        })
        .unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook::new(
        "restart",
        marker_dir.clone(),
        Arc::clone(&events),
    ));

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(cp_listener.local_addr().unwrap(), &tmp.0, launcher, 0)
        .with_cgroup_root(&mock_cg)
        .with_job_lifecycle_hook(hook);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let exit_rec = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit_rec.attempt, recovered_attempt);
    assert_eq!(exit_rec.epoch, recovered_epoch);

    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(stale_dir.join("cgroup.kill")).is_ok_and(|s| s == "1\n")
    }));
    assert_eq!(
        fs::read_to_string(stale_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );
    assert!(
        !sibling_dir.join("cgroup.kill").exists(),
        "restart recovery must not touch sibling epoch cgroup directory"
    );

    drop(cp);
    worker.join().unwrap().unwrap();

    let recorded = events.lock().unwrap();
    assert!(recorded.iter().any(|e| matches!(
        e,
        HookEvent::OnExitCommitted {
            hook: "restart",
            job_id: j,
            attempt: 2,
            epoch: PlacementEpoch(3),
        } if *j == job_id
    )));
}
