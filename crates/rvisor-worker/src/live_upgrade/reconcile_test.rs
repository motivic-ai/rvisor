use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Command;

use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm};
use rvisor_worker_switch::{LeftOutJob, SwitchUpgradeError};

use super::{DeadHandoverJobReason, reconcile_committed_handover};
use crate::live_upgrade::{
    CommittedWorkerHandover, HandoverEnvelope, HandoverJobRecord, JobRunLayout,
};

fn test_record(job_id: JobId, warden_pid: u32, fd_count: u16) -> HandoverJobRecord {
    HandoverJobRecord {
        job_id,
        attempt: 1,
        epoch: 1,
        runtime_is_bare: false,
        warden_pid,
        fd_count,
    }
}

fn spawn_and_reap_exited_pid() -> u32 {
    let mut child = Command::new("/bin/true")
        .spawn()
        .expect("spawn short-lived process");
    let pid = child.id();
    let _ = child.wait();
    pid
}

#[test]
fn reconcile_separates_live_dead_left_out_and_prunes_orphan_dirs() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let root = tmp.path();

    let live_job = JobId::new(1, 1);
    let closed_sock_job = JobId::new(1, 2);
    let dead_pid_job = JobId::new(1, 3);
    let exit_journal_job = JobId::new(1, 4);
    let left_out_job = JobId::new(1, 5);
    let orphan_job = JobId::new(1, 99);

    for job in [
        live_job,
        closed_sock_job,
        dead_pid_job,
        exit_journal_job,
        left_out_job,
        orphan_job,
    ] {
        JobRunLayout::for_job(root, job)
            .ensure_dirs()
            .expect("ensure job dir");
    }
    fs::write(
        JobRunLayout::for_job(root, exit_journal_job).exit_journal_path(),
        b"exited",
    )
    .expect("write exit journal");

    let (live_fd, _live_peer) = UnixStream::pair().expect("live pair");
    let (closed_fd, closed_peer) = UnixStream::pair().expect("closed pair");
    drop(closed_peer);
    let (dead_pid_fd, _dead_pid_peer) = UnixStream::pair().expect("dead pid pair");
    let (exit_j_fd, _exit_j_peer) = UnixStream::pair().expect("exit journal pair");
    let (left_out_fd, _left_out_peer) = UnixStream::pair().expect("left out pair");

    let dead_pid = spawn_and_reap_exited_pid();
    let my_pid = std::process::id();

    let envelope = HandoverEnvelope {
        worker_id: 42,
        lease_term: LeaseTerm(3),
        highest_leader_term: LeaderTerm(7),
        worker_binary_version: 2,
        listen_fd_count: 0,
        standby_switch_fd_count: 0,
        jobs: vec![
            test_record(live_job, my_pid, 1),
            test_record(closed_sock_job, my_pid, 1),
            test_record(dead_pid_job, dead_pid, 1),
            test_record(exit_journal_job, my_pid, 1),
            test_record(left_out_job, my_pid, 1),
        ],
    };

    let committed = CommittedWorkerHandover {
        envelope,
        listen_fds: Vec::new(),
        job_fds: vec![
            OwnedFd::from(live_fd),
            OwnedFd::from(closed_fd),
            OwnedFd::from(dead_pid_fd),
            OwnedFd::from(exit_j_fd),
            OwnedFd::from(left_out_fd),
        ],
        net: None,
        left_out: vec![LeftOutJob {
            job_id: left_out_job,
            error: SwitchUpgradeError::SandboxMismatch(left_out_job),
        }],
    };

    let reconciled = reconcile_committed_handover(committed, Some(root)).expect("reconcile");
    assert_eq!(reconciled.adopted_jobs.len(), 1);
    assert_eq!(reconciled.adopted_jobs[0].record.job_id, live_job);
    assert_eq!(reconciled.adopted_jobs[0].fds.len(), 1);

    assert_eq!(reconciled.dead_jobs.len(), 4);
    assert_eq!(reconciled.dead_jobs[0].record.job_id, closed_sock_job);
    assert_eq!(
        reconciled.dead_jobs[0].reason,
        DeadHandoverJobReason::ControlSocketClosed
    );
    assert_eq!(reconciled.dead_jobs[1].record.job_id, dead_pid_job);
    assert_eq!(
        reconciled.dead_jobs[1].reason,
        DeadHandoverJobReason::ProcessExited
    );
    assert_eq!(reconciled.dead_jobs[2].record.job_id, exit_journal_job);
    assert_eq!(
        reconciled.dead_jobs[2].reason,
        DeadHandoverJobReason::ExitJournalPresent
    );
    assert_eq!(reconciled.dead_jobs[3].record.job_id, left_out_job);
    assert!(matches!(
        reconciled.dead_jobs[3].reason,
        DeadHandoverJobReason::SwitchNicLeftOut(_)
    ));

    assert_eq!(reconciled.left_out_jobs.len(), 1);
    assert!(JobRunLayout::for_job(root, live_job).job_dir().exists());
    for pruned in [
        closed_sock_job,
        dead_pid_job,
        exit_journal_job,
        left_out_job,
        orphan_job,
    ] {
        assert!(
            !JobRunLayout::for_job(root, pruned).job_dir().exists(),
            "stale/dead job dir {pruned} must be pruned"
        );
        assert!(reconciled.pruned_orphan_dirs.contains(&pruned));
    }
}
