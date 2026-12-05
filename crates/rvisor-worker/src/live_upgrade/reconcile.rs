//! Standby handover takeover reconciliation: separates surviving live jobs from jobs
//! whose virtual switch NIC was left out or that exited mid-handover, detaches dead/left-out
//! jobs from [`WorkerNet`], and prunes stale/orphaned job directories under `run_root`.

#[cfg(unix)]
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use rvisor_protocol::JobId;
#[cfg(unix)]
use rvisor_worker_switch::LeftOutJob;

#[cfg(unix)]
use crate::net::WorkerNet;

#[cfg(unix)]
use super::coordinator::CommittedWorkerHandover;
#[cfg(unix)]
use super::layout::{JobRunLayout, scan_job_run_dirs};
#[cfg(unix)]
use super::wire::HandoverEnvelope;
use super::wire::HandoverJobRecord;

/// A live job from [`HandoverEnvelope`] verified healthy during standby takeover.
#[cfg(unix)]
#[derive(Debug)]
pub struct AdoptedHandoverJob {
    pub record: HandoverJobRecord,
    pub fds: Vec<OwnedFd>,
}

/// Reason a job listed in [`HandoverEnvelope`] could not be adopted as live during standby
/// takeover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeadHandoverJobReason {
    /// The job's virtual switch NIC was omitted during Phase 2 switch commit.
    SwitchNicLeftOut(String),
    /// One of the job's transferred control FDs closed or hung up mid-handover.
    ControlSocketClosed,
    /// The job's recorded warden/process PID is no longer alive (or is a zombie).
    ProcessExited,
    /// The job's on-disk run directory already contains an `exit.journal` file.
    ExitJournalPresent,
}

/// A job listed in [`HandoverEnvelope`] that died mid-handover or whose NIC was left out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeadHandoverJob {
    pub record: HandoverJobRecord,
    pub reason: DeadHandoverJobReason,
}

/// Result of reconciling a [`CommittedWorkerHandover`] on the standby worker.
#[cfg(unix)]
pub struct HandoverReconciliation {
    pub envelope: HandoverEnvelope,
    pub listen_fds: Vec<OwnedFd>,
    pub net: Option<WorkerNet>,
    /// Live jobs verified healthy and ready for standby supervision.
    pub adopted_jobs: Vec<AdoptedHandoverJob>,
    /// Envelope jobs that died mid-handover or whose NIC was left out, detached from `net`
    /// and excluded from live adoption.
    pub dead_jobs: Vec<DeadHandoverJob>,
    /// Raw [`LeftOutJob`] entries surfaced by `StandbyWorkerNet::commit_from_peer`.
    pub left_out_jobs: Vec<LeftOutJob>,
    /// Stale/orphaned per-job directories under `<run_root>/jobs/` pruned during takeover.
    pub pruned_orphan_dirs: Vec<JobId>,
}

#[cfg(target_os = "linux")]
fn is_pid_alive(raw_pid: u32) -> bool {
    if raw_pid == 0 {
        return true;
    }
    let Ok(pid_i32) = i32::try_from(raw_pid) else {
        return false;
    };
    let Some(pid) = rustix::process::Pid::from_raw(pid_i32) else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) | Err(rustix::io::Errno::PERM) => {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{raw_pid}/stat"))
                && let Some(rparen) = stat.rfind(')')
                && let Some(state) = stat[rparen + 1..].trim_start().chars().next()
                && matches!(state, 'Z' | 'X' | 'x')
            {
                return false;
            }
            true
        }
        Err(_) => false,
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_pid_alive(_raw_pid: u32) -> bool {
    true
}

#[cfg(target_os = "linux")]
fn is_control_fd_alive(fd: &OwnedFd) -> bool {
    let mut byte = [0u8; 1];
    match rustix::net::recv(
        fd,
        &mut byte[..],
        rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::DONTWAIT,
    ) {
        Ok((0, _)) => false,
        Ok((_, _)) => true,
        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => true,
        Err(_) => false,
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_control_fd_alive(_fd: &OwnedFd) -> bool {
    true
}

/// Reconcile a [`CommittedWorkerHandover`] on the standby worker:
///
/// 1. Splits transferred `job_fds` across `envelope.jobs` in wire order (`fd_count`).
/// 2. Detects jobs whose virtual switch NIC was left out (`committed.left_out`) or that
///    exited mid-handover (exit journal present, dead/zombie `warden_pid`, or closed control
///    socket FD), detaches them from `committed.net`, drops their FDs, and records them in
///    `dead_jobs` without blocking or failing surviving jobs.
/// 3. When `run_root` is provided, scans `<run_root>/jobs/` and removes any stale/orphaned
///    per-job directory that does not belong to a surviving adopted job.
#[cfg(unix)]
pub fn reconcile_committed_handover(
    committed: CommittedWorkerHandover,
    run_root: Option<&Path>,
) -> io::Result<HandoverReconciliation> {
    let left_out_map: HashMap<JobId, String> = committed
        .left_out
        .iter()
        .map(|lo| (lo.job_id, lo.error.to_string()))
        .collect();

    let mut fd_iter = committed.job_fds.into_iter();
    let mut adopted_jobs = Vec::with_capacity(committed.envelope.jobs.len());
    let mut adopted_ids = HashSet::with_capacity(committed.envelope.jobs.len());
    let mut dead_jobs = Vec::new();

    for record in &committed.envelope.jobs {
        let fds: Vec<OwnedFd> = fd_iter
            .by_ref()
            .take(usize::from(record.fd_count))
            .collect();
        let dead_reason = if let Some(err_msg) = left_out_map.get(&record.job_id) {
            Some(DeadHandoverJobReason::SwitchNicLeftOut(err_msg.clone()))
        } else if run_root.is_some_and(|root| {
            JobRunLayout::for_job(root, record.job_id)
                .exit_journal_path()
                .exists()
        }) {
            Some(DeadHandoverJobReason::ExitJournalPresent)
        } else if !is_pid_alive(record.warden_pid) {
            Some(DeadHandoverJobReason::ProcessExited)
        } else if fds.iter().any(|fd| !is_control_fd_alive(fd)) {
            Some(DeadHandoverJobReason::ControlSocketClosed)
        } else {
            None
        };

        if let Some(reason) = dead_reason {
            drop(fds);
            if let Some(ref net) = committed.net {
                net.detach(record.job_id);
            }
            dead_jobs.push(DeadHandoverJob {
                record: record.clone(),
                reason,
            });
        } else {
            adopted_ids.insert(record.job_id);
            adopted_jobs.push(AdoptedHandoverJob {
                record: record.clone(),
                fds,
            });
        }
    }

    // Belt-and-suspenders: detach any left-out switch job that was not in `envelope.jobs`.
    if let Some(ref net) = committed.net {
        for lo in &committed.left_out {
            if !adopted_ids.contains(&lo.job_id) {
                net.detach(lo.job_id);
            }
        }
    }

    let mut pruned_orphan_dirs = Vec::new();
    if let Some(root) = run_root {
        for (job_id, layout) in scan_job_run_dirs(root)? {
            if !adopted_ids.contains(&job_id) {
                layout.remove_all()?;
                pruned_orphan_dirs.push(job_id);
            }
        }
    }

    Ok(HandoverReconciliation {
        envelope: committed.envelope,
        listen_fds: committed.listen_fds,
        net: committed.net,
        adopted_jobs,
        dead_jobs,
        left_out_jobs: committed.left_out,
        pruned_orphan_dirs,
    })
}

#[cfg(all(test, target_os = "linux"))]
#[path = "reconcile_test.rs"]
mod tests;
