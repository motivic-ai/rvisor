//! Atomic-rollback active upgrade coordinator, standby handover session, virtual switch
//! two-phase handover orchestration, and GPU broker handover adoption.

use std::collections::HashMap;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

use rvisor_protocol::JobId;
#[cfg(unix)]
use rvisor_protocol::WorkerId;
use rvisor_warden_gpu::scrub::GpuSlotKey;
#[cfg(unix)]
use rvisor_worker_switch::LeftOutJob;
use rvisor_worker_switch::{UpgradeCommitSummary, UpgradePrepareSummary};

use crate::gpu_broker::{BrokerAdoptionReport, GpuBrokerManager};
use crate::hooks::GpuCleanupHook;
#[cfg(unix)]
use crate::net::{NetConfig, StandbyNetPrepareFault, StandbyWorkerNet, WorkerNet};

use super::UpgradeError;
#[cfg(unix)]
use super::reconcile::{HandoverReconciliation, reconcile_committed_handover};
#[cfg(unix)]
use super::transport::{
    recv_handover, recv_handover_ack, send_handover, send_handover_ack, send_handover_request,
};
use super::wire::{HandoverAck, HandoverEnvelope, WorkerUpgradeState, handover_job_ids};

/// Coordinates the active worker's live self-upgrade state machine with atomic rollback.
///
/// State transitions:
/// - `Active -> Upgrading` via [`Self::begin_upgrade`].
/// - `Upgrading -> HandedOff` only upon receiving [`HandoverAck::Accepted`].
/// - `Upgrading -> Active` automatically on [`HandoverAck::Rejected`], I/O error, EOF, or
///   timeout, while the caller's borrowed file descriptors remain open and untouched.
#[derive(Debug)]
pub struct WorkerUpgradeCoordinator {
    state: WorkerUpgradeState,
}

impl Default for WorkerUpgradeCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerUpgradeCoordinator {
    /// Create a new coordinator starting in [`WorkerUpgradeState::Active`].
    pub fn new() -> Self {
        Self {
            state: WorkerUpgradeState::Active,
        }
    }

    /// Return the current upgrade state.
    pub fn state(&self) -> WorkerUpgradeState {
        self.state
    }

    /// Transition `Active -> Upgrading`. Rejects double-upgrade or upgrades after handoff.
    pub fn begin_upgrade(&mut self) -> Result<(), UpgradeError> {
        if self.state != WorkerUpgradeState::Active {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Active,
                actual: self.state,
            });
        }
        self.state = WorkerUpgradeState::Upgrading;
        Ok(())
    }

    /// Explicitly roll back `Upgrading -> Active` if setup fails before [`Self::execute_handover`].
    pub fn abort_upgrade(&mut self) -> Result<(), UpgradeError> {
        if self.state != WorkerUpgradeState::Upgrading {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Upgrading,
                actual: self.state,
            });
        }
        self.state = WorkerUpgradeState::Active;
        Ok(())
    }

    /// Execute the handover over `sock` with `ack_timeout`.
    ///
    /// Transitions to [`WorkerUpgradeState::HandedOff`] if and only if the standby returns
    /// [`HandoverAck::Accepted`]. On [`HandoverAck::Rejected`] or any transport/timeout error,
    /// atomically rolls back to [`WorkerUpgradeState::Active`] and returns `Err(...)`.
    #[cfg(unix)]
    pub fn execute_handover(
        &mut self,
        sock: &UnixStream,
        envelope: &HandoverEnvelope,
        fds: &[BorrowedFd<'_>],
        ack_timeout: Duration,
    ) -> Result<HandoverAck, UpgradeError> {
        if self.state != WorkerUpgradeState::Upgrading {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Upgrading,
                actual: self.state,
            });
        }

        let prev_read = sock.read_timeout().ok().flatten();
        let prev_write = sock.write_timeout().ok().flatten();

        if let Err(err) = sock
            .set_read_timeout(Some(ack_timeout))
            .and_then(|()| sock.set_write_timeout(Some(ack_timeout)))
        {
            let _ = sock.set_read_timeout(prev_read);
            let _ = sock.set_write_timeout(prev_write);
            self.state = WorkerUpgradeState::Active;
            return Err(UpgradeError::Io(err));
        }

        let result = send_handover(sock, envelope, fds);

        let _ = sock.set_read_timeout(prev_read);
        let _ = sock.set_write_timeout(prev_write);

        match result {
            Ok(ack @ HandoverAck::Accepted { .. }) => {
                self.state = WorkerUpgradeState::HandedOff;
                Ok(ack)
            }
            Ok(HandoverAck::Rejected { reason }) => {
                self.state = WorkerUpgradeState::Active;
                Err(UpgradeError::Rejected { reason })
            }
            Err(err) => {
                self.state = WorkerUpgradeState::Active;
                Err(err)
            }
        }
    }

    /// Execute the end-to-end worker + virtual switch live self-upgrade (`U5` + `StandbySwitch`).
    ///
    /// When `net` is `Some`:
    /// 1. Allocates a `UnixStream::pair()` (`active_switch_sock`, `standby_switch_sock`), sets
    ///    `standby_switch_fd_count = 1` on the wire envelope, and sends `[listen_fds,
    ///    standby_switch_sock, job_fds]` over `handover_sock`.
    /// 2. Runs Phase 1 switch prepare (`net.prepare_live_upgrade(&active_switch_sock)`) while the
    ///    active switch remains live and continues forwarding frames.
    /// 3. Awaits the standby worker's [`HandoverAck`]:
    ///    - On [`HandoverAck::Accepted`]: transitions `Upgrading -> HandedOff` and runs Phase 2
    ///      commit (`net.commit_live_upgrade(&active_switch_sock)`), stopping the switch, joining
    ///      its thread, and detaching live SHM rings without setting `STATE_CLOSED`.
    ///    - On [`HandoverAck::Rejected`] or any transport/timeout/switch-prepare error: rolls back
    ///      `Upgrading -> Active` without stopping `net`, leaving all live sandboxes uninterrupted.
    #[cfg(unix)]
    pub fn execute_handover_with_net(
        &mut self,
        handover_sock: &UnixStream,
        envelope: &HandoverEnvelope,
        listen_fds: &[BorrowedFd<'_>],
        job_fds: &[BorrowedFd<'_>],
        net: Option<&WorkerNet>,
        ack_timeout: Duration,
    ) -> Result<WorkerNetHandoverOutcome, UpgradeError> {
        if self.state != WorkerUpgradeState::Upgrading {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::Upgrading,
                actual: self.state,
            });
        }

        if listen_fds.len() != usize::from(envelope.listen_fd_count) {
            self.state = WorkerUpgradeState::Active;
            return Err(UpgradeError::Protocol(format!(
                "listen_fds length ({}) does not match envelope.listen_fd_count ({})",
                listen_fds.len(),
                envelope.listen_fd_count
            )));
        }
        let expected_job_fds: usize = envelope
            .jobs
            .iter()
            .try_fold(0usize, |acc, j| acc.checked_add(usize::from(j.fd_count)))
            .ok_or_else(|| {
                self.state = WorkerUpgradeState::Active;
                UpgradeError::Protocol("job FD count overflow".into())
            })?;
        if job_fds.len() != expected_job_fds {
            self.state = WorkerUpgradeState::Active;
            return Err(UpgradeError::Protocol(format!(
                "job_fds length ({}) does not match envelope job FD total ({expected_job_fds})",
                job_fds.len()
            )));
        }

        let prev_read = handover_sock.read_timeout().ok().flatten();
        let prev_write = handover_sock.write_timeout().ok().flatten();

        if let Err(err) = handover_sock
            .set_read_timeout(Some(ack_timeout))
            .and_then(|()| handover_sock.set_write_timeout(Some(ack_timeout)))
        {
            let _ = handover_sock.set_read_timeout(prev_read);
            let _ = handover_sock.set_write_timeout(prev_write);
            self.state = WorkerUpgradeState::Active;
            return Err(UpgradeError::Io(err));
        }

        let mut wire_envelope = envelope.clone();
        wire_envelope.standby_switch_fd_count = u16::from(net.is_some());

        let result = match net {
            Some(worker_net) => (|| -> Result<WorkerNetHandoverOutcome, UpgradeError> {
                let (active_switch_sock, standby_switch_sock) = UnixStream::pair()?;
                active_switch_sock.set_read_timeout(Some(ack_timeout))?;
                active_switch_sock.set_write_timeout(Some(ack_timeout))?;

                let mut all_fds = Vec::with_capacity(listen_fds.len() + 1 + job_fds.len());
                all_fds.extend_from_slice(listen_fds);
                all_fds.push(standby_switch_sock.as_fd());
                all_fds.extend_from_slice(job_fds);

                send_handover_request(handover_sock, &wire_envelope, &all_fds)?;
                // Release our local copy of the peer end so EOF propagates immediately if standby
                // drops its side on abort/failure.
                drop(standby_switch_sock);

                let switch_prepare = worker_net.prepare_live_upgrade(&active_switch_sock)?;
                let ack = recv_handover_ack(handover_sock)?;
                match ack {
                    HandoverAck::Accepted { .. } => {
                        self.state = WorkerUpgradeState::HandedOff;
                        let switch_commit = worker_net.commit_live_upgrade(&active_switch_sock)?;
                        Ok(WorkerNetHandoverOutcome {
                            ack,
                            switch_prepare: Some(switch_prepare),
                            switch_commit: Some(switch_commit),
                        })
                    }
                    HandoverAck::Rejected { reason } => Err(UpgradeError::Rejected { reason }),
                }
            })(),
            None => (|| -> Result<WorkerNetHandoverOutcome, UpgradeError> {
                let mut all_fds = Vec::with_capacity(listen_fds.len() + job_fds.len());
                all_fds.extend_from_slice(listen_fds);
                all_fds.extend_from_slice(job_fds);

                let ack = send_handover(handover_sock, &wire_envelope, &all_fds)?;
                match ack {
                    HandoverAck::Accepted { .. } => {
                        self.state = WorkerUpgradeState::HandedOff;
                        Ok(WorkerNetHandoverOutcome {
                            ack,
                            switch_prepare: None,
                            switch_commit: None,
                        })
                    }
                    HandoverAck::Rejected { reason } => Err(UpgradeError::Rejected { reason }),
                }
            })(),
        };

        let _ = handover_sock.set_read_timeout(prev_read);
        let _ = handover_sock.set_write_timeout(prev_write);

        if result.is_err() && self.state == WorkerUpgradeState::Upgrading {
            self.state = WorkerUpgradeState::Active;
        }
        result
    }

    /// Release outgoing (blue) worker ownership of confined `gpuio` broker child
    /// handles for all jobs in `envelope` after handover has committed (`HandedOff`),
    /// without killing any broker process or removing its cgroup/socket/record.
    ///
    /// Refuses with [`UpgradeError::InvalidState`] if the coordinator is not in
    /// [`WorkerUpgradeState::HandedOff`] so a rolled-back upgrade never drops
    /// broker ownership prematurely.
    pub fn release_gpu_brokers_after_handoff(
        &self,
        envelope: &HandoverEnvelope,
        gpu_broker: &GpuBrokerManager,
    ) -> Result<usize, UpgradeError> {
        if self.state != WorkerUpgradeState::HandedOff {
            return Err(UpgradeError::InvalidState {
                expected: WorkerUpgradeState::HandedOff,
                actual: self.state,
            });
        }
        let handed_over = handover_job_ids(envelope);
        Ok(gpu_broker.release_handover_ownership(&handed_over))
    }

    /// Execute the handover over `sock` and, upon [`HandoverAck::Accepted`] commit,
    /// release outgoing (blue) worker GPU broker ownership for all handed-over jobs
    /// without killing any broker processes.
    ///
    /// On rejection or transport error, atomically rolls back to
    /// [`WorkerUpgradeState::Active`] and retains full GPU broker ownership.
    #[cfg(unix)]
    pub fn execute_handover_with_gpu(
        &mut self,
        sock: &UnixStream,
        envelope: &HandoverEnvelope,
        fds: &[BorrowedFd<'_>],
        gpu_broker: Option<&GpuBrokerManager>,
        ack_timeout: Duration,
    ) -> Result<(HandoverAck, usize), UpgradeError> {
        let ack = self.execute_handover(sock, envelope, fds, ack_timeout)?;
        let released = match gpu_broker {
            Some(mgr) => self.release_gpu_brokers_after_handoff(envelope, mgr)?,
            None => 0,
        };
        Ok((ack, released))
    }
}

/// Summary of GPU broker adoption and slot-lease restoration performed on the
/// standby (green) worker when accepting a live-upgrade [`HandoverEnvelope`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuHandoverAdoptionSummary {
    /// Result of adopting live brokers and cleaning up dead/orphan brokers.
    pub broker_report: BrokerAdoptionReport,
    /// Total number of GPU slots restored as actively leased for adopted jobs.
    pub leased_slots_restored: usize,
    /// Per-job slot-lease restoration errors, if any.
    pub lease_restore_errors: Vec<(JobId, String)>,
}

/// Adopt live `gpuio` brokers for jobs listed in `envelope`, tear down any dead
/// handed-over or unreferenced orphan brokers, register adopted broker sockets
/// with `gpu_cleanup`, and restore active GPU slot leases for live adopted jobs.
///
/// Slots belonging to brokers that already died (`broker_report.dead_cleaned`)
/// are NOT marked leased so they remain `Dirty` and eligible for scrubbing.
pub fn adopt_handover_gpu_state(
    envelope: &HandoverEnvelope,
    gpu_broker: &GpuBrokerManager,
    gpu_cleanup: &GpuCleanupHook,
    job_gpu_slots: &HashMap<JobId, Vec<GpuSlotKey>>,
) -> GpuHandoverAdoptionSummary {
    let handed_over = handover_job_ids(envelope);
    let broker_report = gpu_broker.adopt_handover_brokers(&handed_over);
    let mut leased_slots_restored = 0usize;
    let mut lease_restore_errors = Vec::new();

    for adopted in &broker_report.adopted {
        gpu_cleanup.register_gpuio_broker(adopted.job_id, adopted.socket_path.clone());
        if let Some(slots) = job_gpu_slots.get(&adopted.job_id)
            && !slots.is_empty()
        {
            match gpu_cleanup.adopt_leased_slots(adopted.job_id, slots) {
                Ok(()) => leased_slots_restored += slots.len(),
                Err(err) => lease_restore_errors.push((adopted.job_id, err)),
            }
        }
    }

    GpuHandoverAdoptionSummary {
        broker_report,
        leased_slots_restored,
        lease_restore_errors,
    }
}

/// Summary returned by [`WorkerUpgradeCoordinator::execute_handover_with_net`] on commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerNetHandoverOutcome {
    pub ack: HandoverAck,
    pub switch_prepare: Option<UpgradePrepareSummary>,
    pub switch_commit: Option<UpgradeCommitSummary>,
}

/// Decoded handover payload and split file descriptors received by the standby worker.
#[cfg(unix)]
pub struct ReceivedWorkerHandover {
    pub envelope: HandoverEnvelope,
    pub listen_fds: Vec<OwnedFd>,
    pub job_fds: Vec<OwnedFd>,
    pub standby_switch_sock: Option<UnixStream>,
}

/// Receive a [`HandoverEnvelope`] and its transferred FDs on the standby worker, splitting them
/// in wire order: `listen_fds`, optional `standby_switch_sock` (when `standby_switch_fd_count == 1`),
/// and `job_fds`.
#[cfg(unix)]
pub fn recv_worker_handover(sock: &UnixStream) -> Result<ReceivedWorkerHandover, UpgradeError> {
    let (envelope, fds) = recv_handover(sock)?;
    if envelope.standby_switch_fd_count > 1 {
        return Err(UpgradeError::Protocol(format!(
            "standby_switch_fd_count {} exceeds supported maximum (1)",
            envelope.standby_switch_fd_count
        )));
    }
    let listen_count = usize::from(envelope.listen_fd_count);
    let switch_count = usize::from(envelope.standby_switch_fd_count);
    let mut iter = fds.into_iter();
    let listen_fds: Vec<OwnedFd> = iter.by_ref().take(listen_count).collect();
    let standby_switch_sock = if switch_count == 1 {
        let fd = iter.next().ok_or_else(|| {
            UpgradeError::Protocol("missing standby switch FD in handover payload".into())
        })?;
        Some(UnixStream::from(fd))
    } else {
        None
    };
    let job_fds: Vec<OwnedFd> = iter.collect();
    Ok(ReceivedWorkerHandover {
        envelope,
        listen_fds,
        job_fds,
        standby_switch_sock,
    })
}

/// Prepared standby-worker handover session holding transferred FDs and an optional read-only
/// [`StandbyWorkerNet`] (zero shared-memory writes until [`Self::accept_and_commit`]).
#[cfg(unix)]
pub struct StandbyHandoverSession {
    pub envelope: HandoverEnvelope,
    pub listen_fds: Vec<OwnedFd>,
    pub job_fds: Vec<OwnedFd>,
    standby_switch_sock: Option<UnixStream>,
    standby_net: Option<StandbyWorkerNet>,
}

/// Live state owned by the standby worker after [`StandbyHandoverSession::accept_and_commit`].
#[cfg(unix)]
pub struct CommittedWorkerHandover {
    pub envelope: HandoverEnvelope,
    pub listen_fds: Vec<OwnedFd>,
    pub job_fds: Vec<OwnedFd>,
    pub net: Option<WorkerNet>,
    /// Jobs whose virtual switch NIC could not be imported during Phase 2 commit and must be
    /// detached/reported rather than adopted as live.
    pub left_out: Vec<LeftOutJob>,
}

#[cfg(unix)]
impl CommittedWorkerHandover {
    /// Adopt live handed-over `gpuio` brokers, clean up dead/orphan brokers,
    /// and restore active GPU slot leases for all live handed-over GPU jobs.
    pub fn adopt_gpu_state(
        &self,
        gpu_broker: &GpuBrokerManager,
        gpu_cleanup: &GpuCleanupHook,
        job_gpu_slots: &HashMap<JobId, Vec<GpuSlotKey>>,
    ) -> GpuHandoverAdoptionSummary {
        adopt_handover_gpu_state(&self.envelope, gpu_broker, gpu_cleanup, job_gpu_slots)
    }

    /// Reconcile adopted jobs, left-out switch NICs, mid-handover dead jobs, and stale on-disk
    /// job run directories under `run_root`.
    pub fn reconcile(self, run_root: Option<&Path>) -> io::Result<HandoverReconciliation> {
        reconcile_committed_handover(self, run_root)
    }
}

#[cfg(unix)]
fn propagate_socket_timeouts(from: &UnixStream, to: &UnixStream) -> io::Result<()> {
    to.set_read_timeout(from.read_timeout()?)?;
    to.set_write_timeout(from.write_timeout()?)?;
    Ok(())
}

#[cfg(unix)]
impl StandbyHandoverSession {
    /// Receive the handover envelope + FDs on `handover_sock` and, if the active worker transferred
    /// a standby switch socket (`standby_switch_fd_count == 1`), run Phase 1 switch prepare in
    /// lockstep with the active worker (zero SHM writes), including pre-preparing the egress
    /// uplink and pre-spawning the parked `worker-switch` dataplane thread.
    pub fn prepare(
        handover_sock: &UnixStream,
        net_cfg: Option<(&NetConfig, WorkerId, u16, [u8; 32])>,
    ) -> Result<Self, UpgradeError> {
        Self::prepare_with_fault(handover_sock, net_cfg, StandbyNetPrepareFault::None)
    }

    /// Like [`Self::prepare`], with an optional Phase 1 network fault-injection hook for
    /// deterministic rollback testing without `unsafe`.
    pub fn prepare_with_fault(
        handover_sock: &UnixStream,
        net_cfg: Option<(&NetConfig, WorkerId, u16, [u8; 32])>,
        net_fault: StandbyNetPrepareFault,
    ) -> Result<Self, UpgradeError> {
        let received = recv_worker_handover(handover_sock)?;
        let (standby_switch_sock, standby_net) = match received.standby_switch_sock {
            Some(switch_sock) => {
                let (cfg, worker_id, region_id, tunnel_key) = net_cfg.ok_or_else(|| {
                    UpgradeError::Protocol(
                        "active worker transferred a standby switch FD but standby has no NetConfig"
                            .into(),
                    )
                })?;
                propagate_socket_timeouts(handover_sock, &switch_sock)?;
                let standby_net = StandbyWorkerNet::prepare_from_peer_with_fault(
                    cfg,
                    worker_id,
                    region_id,
                    tunnel_key,
                    &switch_sock,
                    net_fault,
                )?;
                (Some(switch_sock), Some(standby_net))
            }
            None => (None, None),
        };
        Ok(Self {
            envelope: received.envelope,
            listen_fds: received.listen_fds,
            job_fds: received.job_fds,
            standby_switch_sock,
            standby_net,
        })
    }

    /// Run [`Self::prepare`] and, if Phase 1 fails for any reason after peer authentication
    /// (uplink preparation failure, switch thread spawn failure, home-network mismatch, etc.),
    /// abort with zero SHM writes and send [`HandoverAck::Rejected`] back to the active worker
    /// so it atomically rolls back to [`WorkerUpgradeState::Active`].
    pub fn prepare_or_reject(
        handover_sock: &UnixStream,
        net_cfg: Option<(&NetConfig, WorkerId, u16, [u8; 32])>,
    ) -> Result<Self, UpgradeError> {
        Self::prepare_or_reject_with_fault(handover_sock, net_cfg, StandbyNetPrepareFault::None)
    }

    /// Like [`Self::prepare_or_reject`], with an optional Phase 1 network fault-injection hook.
    pub fn prepare_or_reject_with_fault(
        handover_sock: &UnixStream,
        net_cfg: Option<(&NetConfig, WorkerId, u16, [u8; 32])>,
        net_fault: StandbyNetPrepareFault,
    ) -> Result<Self, UpgradeError> {
        match Self::prepare_with_fault(handover_sock, net_cfg, net_fault) {
            Ok(session) => Ok(session),
            Err(err) => {
                if !matches!(err, UpgradeError::PeerAuthFailed { .. }) {
                    let _ = send_handover_ack(
                        handover_sock,
                        &HandoverAck::Rejected {
                            reason: err.to_string(),
                        },
                    );
                }
                Err(err)
            }
        }
    }

    /// Borrow the prepared [`StandbyWorkerNet`], if the active worker transferred one.
    pub fn standby_net(&self) -> Option<&StandbyWorkerNet> {
        self.standby_net.as_ref()
    }

    /// Accept the handover by sending [`HandoverAck::Accepted`] over `handover_sock` and, if a
    /// [`StandbyWorkerNet`] was prepared, committing it into a live [`WorkerNet`] in lockstep with
    /// the active worker's Phase 2 commit.
    pub fn accept_and_commit(
        self,
        handover_sock: &UnixStream,
        standby_pid: u32,
        standby_version: u64,
    ) -> Result<CommittedWorkerHandover, UpgradeError> {
        let standby_net = self.standby_net.map(|net| {
            let anchor = net.import_anchor();
            (net, anchor)
        });
        send_handover_ack(
            handover_sock,
            &HandoverAck::Accepted {
                standby_pid,
                standby_version,
            },
        )?;
        let (net, left_out) = match (standby_net, self.standby_switch_sock) {
            (Some((standby_net, anchor)), Some(switch_sock)) => {
                propagate_socket_timeouts(handover_sock, &switch_sock)?;
                let (net, left_out) = standby_net.commit_from_peer(&switch_sock, anchor)?;
                (Some(net), left_out)
            }
            _ => (None, Vec::new()),
        };
        Ok(CommittedWorkerHandover {
            envelope: self.envelope,
            listen_fds: self.listen_fds,
            job_fds: self.job_fds,
            net,
            left_out,
        })
    }

    /// Abort the prepared switch upgrade (zero SHM writes) and send [`HandoverAck::Rejected`] back
    /// to the active worker so it rolls back cleanly to [`WorkerUpgradeState::Active`].
    pub fn reject_and_abort(
        self,
        handover_sock: &UnixStream,
        reason: impl Into<String>,
    ) -> Result<(), UpgradeError> {
        if let Some(standby_net) = self.standby_net {
            standby_net.abort();
        }
        send_handover_ack(
            handover_sock,
            &HandoverAck::Rejected {
                reason: reason.into(),
            },
        )
    }
}
