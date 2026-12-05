use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, CancelRequest, CancelStatus, ExitReason, JobId, LeaderTerm, LeaseTerm, PlacementEpoch,
    ReadyOutcome, SpawnBatch, TerminateRequest, TerminateStatus, WorkerMessage,
};
#[cfg(target_os = "linux")]
use rvisor_protocol::{JobRuntime, SpawnSource};

use crate::harness::{
    ChildGuard, TempDir, accept_and_join, finish_worker, make_spawn_item, read_worker_frame,
    spawn_worker, worker_command, write_fake_warden_launcher, write_worker_msg,
};

#[test]
fn restart_removes_only_canonical_inactive_job_directories() {
    let tmp = TempDir::new("rv-job-dirs");
    let journal = tmp.0.join("journal");
    fs::create_dir(&journal).unwrap();
    let survivors = [
        "s-1-2-3-4.dir",
        "s-1-2-3-A.d",
        "s-1-02-3-4.d",
        "s-1-2-3-4-5.d",
        "s-10000-0-0-0.d",
        "s-0-10000000000000000-0-0.d",
        "s-0-0-100000000-0.d",
        "s-0-0-0-10000000000000000.d",
        "s--0-0-0.d",
        "s-0-0-0.d",
        "p-0-0-0-0.d",
    ];
    for name in survivors {
        fs::create_dir(journal.join(name)).unwrap();
    }
    let file = journal.join("s-1-2-3-4.d");
    fs::write(&file, b"keep").unwrap();
    let link = journal.join("s-1-2-3-5.d");
    symlink(journal.join(survivors[0]), &link).unwrap();
    let stale = journal.join("s-ffff-ffffffffffffffff-ffffffff-ffffffffffffffff.d");
    fs::create_dir(&stale).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let worker = spawn_worker(
        cp.local_addr().unwrap(),
        &tmp.0.join("blobs"),
        &journal,
        &tmp.0.join("unused"),
        None,
    );
    let (conn, _) = accept_and_join(&cp, 31, 1);
    let log = finish_worker(worker, conn);
    assert!(!log.contains("failed to remove job directory"), "{log}");
    assert!(!stale.exists());
    assert!(link.is_symlink());
    assert_eq!(fs::read(file).unwrap(), b"keep");
    for name in survivors {
        assert!(journal.join(name).is_dir(), "{name}");
    }
}

struct RestoreMode(PathBuf);
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn start_logs_a_journal_directory_it_cannot_list_and_serves() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("rv-journal-list");
    let journal = tmp.0.join("journal");
    fs::create_dir_all(&journal).unwrap();
    let _restore = RestoreMode(journal.clone());
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o300)).unwrap();
    if fs::read_dir(&journal).is_ok() {
        return;
    }
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let worker = spawn_worker(
        cp.local_addr().unwrap(),
        &tmp.0.join("blobs"),
        &journal,
        &tmp.0.join("unused"),
        None,
    );
    let (conn, _) = accept_and_join(&cp, 31, 1);
    let log = finish_worker(worker, conn);
    let line = format!("job directories in {} are not swept: ", journal.display());
    assert_eq!(log.matches(&line).count(), 1, "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn restart_retries_job_directory_removal_after_permission_failure() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("rv-job-perm");
    let journal = tmp.0.join("journal");
    let dir = journal.join("s-1-1-1-1.d");
    let protected = dir.join("protected");
    fs::create_dir_all(&protected).unwrap();
    for name in ["disk", "probe"] {
        fs::write(protected.join(name), b"disk").unwrap();
    }
    let restore = RestoreMode(protected.clone());
    fs::set_permissions(&protected, fs::Permissions::from_mode(0o555)).unwrap();
    // The mode refuses this process the removal the worker will try, or the test has no case.
    match fs::remove_file(protected.join("probe")) {
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
        _ => return,
    }
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let start = || {
        spawn_worker(
            cp.local_addr().unwrap(),
            &tmp.0.join("blobs"),
            &journal,
            &tmp.0.join("unused"),
            None,
        )
    };
    let worker = start();
    let (mut conn, _) = accept_and_join(&cp, 31, 1);
    let mut item = make_spawn_item([1; 16], 1, 1, 100, 32);
    item.runtime = JobRuntime::Bare;
    let SpawnSource::ColdBoot { spec } = item.source else {
        unreachable!()
    };
    item.source = SpawnSource::Bare { spec };
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            items: vec![item.clone()],
        }),
        1,
    );
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, msg) = rvisor_worker::wire::read_worker_frame(&mut conn)
            .unwrap()
            .unwrap();
        if let WorkerMessage::ExitReport(rep) = msg {
            assert_eq!(rep.record.job_id, item.job_id);
            break;
        }
        assert!(Instant::now() < until);
    }
    let log = finish_worker(worker, conn);
    let diagnostic = format!(
        "failed to remove job directory {}: Permission denied",
        dir.display()
    );
    assert_eq!(log.matches(&diagnostic).count(), 2, "{log}");
    assert!(protected.join("disk").is_file());
    drop(restore);
    let worker = start();
    let (conn, _) = accept_and_join(&cp, 31, 2);
    finish_worker(worker, conn);
    assert!(!dir.exists());
}

#[test]
fn second_worker_on_a_held_journal_dir_exits_before_join_and_leaves_the_job_running() {
    let tmp = TempDir::new("rvisor-journal-lock");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 31, 1);

    let req_id = [0x62; 16];
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(req_id, 1, 1, 200, 64)],
        }),
        400,
    );
    let (_, _) = read_worker_frame(&mut conn1);
    let (_, ready) = read_worker_frame(&mut conn1);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // A second worker on the same journal directory, with its own listen address. Its cgroup
    // root does not exist, which it would report instead if it opened that before the journal.
    let mut cmd = worker_command(cp_addr, &blob_dir, &journal_dir, &fake_warden);
    cmd.arg("--cgroup-root").arg(tmp.0.join("no-cgroup-root"));
    let mut worker2 = ChildGuard::spawn(&mut cmd);
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker2.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "second worker on a held journal directory must exit"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let output = worker2.wait_with_output();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "journal directory `{}` is held by another worker",
            journal_dir.display()
        )),
        "expected the held-directory error on stderr, got: {stderr}"
    );
    assert!(!stderr.contains("cgroup root"), "{stderr}");
    assert_eq!(
        cp.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "second worker must not connect or attempt join"
    );

    // The first worker's job still runs and still answers.
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            request_id: req_id,
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        401,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn1);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_500,
        }),
        402,
    );
    let (_, term_resp) = read_worker_frame(&mut conn1);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_worker_frame(&mut conn1);
    assert!(matches!(
        exit_rep,
        WorkerMessage::ExitReport(rep)
            if rep.record.job_id == JobId::new(1, 1)
                && rep.record.reason == ExitReason::Exited
                && rep.record.exit_code == 0
    ));
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        403,
    );

    drop(conn1);
    worker1.kill_and_reap();
}
