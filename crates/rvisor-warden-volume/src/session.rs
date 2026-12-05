//! Idempotent volume metadata sessions with sequence replay and epoch-fenced reconnect.
//!
//! [`VolumeSession`] tracks `(volume_id, job_id, placement_epoch, session_id, next_seq)`.
//! Every stateful RPC carries a monotonic `seq: u64`. On transient disconnect, relay
//! restart, leader change, or live move (`reconnect(new_epoch)`), the session opens a
//! fresh session at the target `placement_epoch`, re-presents all active held leases,
//! and replays unacknowledged calls with their original `seq` for exactly-once application.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch};

use crate::error::VolumeClientError;
use crate::proto::{
    DirLeaseEpoch, HeldLease, InodeId, LeaseEpoch, LeaseMode, RecallNotice, SessionId, VolumeId,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse,
};
use crate::transport::VolumeTransport;

/// Default number of automatic session-reopen retries on transient disconnect / stale session.
pub const DEFAULT_MAX_RECONNECT_RETRIES: usize = 2;

/// Choose a non-zero random 64-bit client instance identifier for a new [`VolumeSession`].
fn generate_client_instance() -> u64 {
    RandomState::new().build_hasher().finish().max(1)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum LeaseKey {
    File(InodeId),
    Dir(InodeId),
}

impl LeaseKey {
    fn from_held(lease: HeldLease) -> Self {
        match lease {
            HeldLease::File { inode, .. } => Self::File(inode),
            HeldLease::Dir { dir_inode, .. } => Self::Dir(dir_inode),
        }
    }
}

/// Immutable point-in-time snapshot of [`VolumeSession`] identity and counters.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SessionInfo {
    pub volume_id: VolumeId,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub client_instance: u64,
    pub session_id: SessionId,
    pub next_seq: u64,
    pub leader_term: LeaderTerm,
}

/// Target of an unacknowledged lease acquire replayed during [`VolumeSession::reconnect`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReplayedAcquireTarget {
    File(InodeId),
    Dir(InodeId),
}

/// Outcome of an explicit [`VolumeSession::reconnect`] call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconnectOutcome {
    pub session_id: SessionId,
    pub placement_epoch: PlacementEpoch,
    pub leader_term: LeaderTerm,
    /// Leases that were re-presented on reconnect but had already been revoked by the service.
    pub revoked_leases: Vec<HeldLease>,
    /// Results of replaying any unacknowledged calls with their original sequence numbers.
    pub replayed: Vec<(u64, Result<VolumeResponse, VolumeClientError>)>,
}

struct SessionState {
    placement_epoch: PlacementEpoch,
    session_id: SessionId,
    leader_term: LeaderTerm,
    held_leases: BTreeMap<LeaseKey, HeldLease>,
    pending_unacked: BTreeMap<u64, VolumeRequest>,
    revoked_queue: Vec<HeldLease>,
}

/// Stateful, idempotent client session over a [`VolumeTransport`].
///
/// `state` is never held across [`VolumeTransport::send_request`] calls. `reopen_lock` is held
/// across at most one `OpenSession` RPC in `reopen_if_unchanged` and the open-and-store phase of
/// `reconnect_with_acquire_outcomes` so concurrent callers cannot race `OpenSession` and store a
/// superseded session id; no other mount or session lock is ever held across `reopen_lock`, and
/// nothing holding `state` ever acquires `reopen_lock`.
pub struct VolumeSession<T: VolumeTransport> {
    volume_id: VolumeId,
    job_id: JobId,
    client_instance: u64,
    snapshot_root: Option<BlobId>,
    transport: T,
    next_seq: AtomicU64,
    max_reconnect_retries: usize,
    reopen_lock: Mutex<()>,
    state: Mutex<SessionState>,
}

impl<T: VolumeTransport> VolumeSession<T> {
    /// Open a brand-new session for `(volume_id, job_id, placement_epoch)` re-presenting
    /// `initial_leases` (empty on fresh mount or clone, populated on resume).
    pub fn open(
        volume_id: VolumeId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        initial_leases: Vec<HeldLease>,
        transport: T,
    ) -> Result<(Self, Vec<HeldLease>), VolumeClientError> {
        Self::open_with_retries(
            volume_id,
            job_id,
            placement_epoch,
            initial_leases,
            transport,
            DEFAULT_MAX_RECONNECT_RETRIES,
        )
    }

    /// Open a session with an explicit automatic-reconnect retry budget and starting `next_seq` of `1`.
    pub fn open_with_retries(
        volume_id: VolumeId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        initial_leases: Vec<HeldLease>,
        transport: T,
        max_reconnect_retries: usize,
    ) -> Result<(Self, Vec<HeldLease>), VolumeClientError> {
        Self::open_with_options(
            volume_id,
            job_id,
            placement_epoch,
            initial_leases,
            transport,
            max_reconnect_retries,
            1,
        )
    }

    /// Open a session with explicit retry budget and starting monotonic sequence counter
    /// (used by `restore_resume` so resumed RPCs continue from the snapshot's `next_seq`).
    pub fn open_with_options(
        volume_id: VolumeId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        initial_leases: Vec<HeldLease>,
        transport: T,
        max_reconnect_retries: usize,
        initial_next_seq: u64,
    ) -> Result<(Self, Vec<HeldLease>), VolumeClientError> {
        let client_instance = generate_client_instance();
        let resp = transport.send_request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSession {
                volume_id,
                tenant_id: 0,
                job_id,
                placement_epoch,
                client_instance,
                held_leases: initial_leases.clone(),
            },
        })?;

        let (session_id, leader_term, revoked_leases) = match resp {
            VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                revoked_leases,
            } => (session_id, leader_term, revoked_leases),
            _ => return Err(VolumeClientError::UnexpectedResponse("SessionOpened")),
        };

        let mut held_map = BTreeMap::new();
        for lease in initial_leases {
            held_map.insert(LeaseKey::from_held(lease), lease);
        }
        for revoked in &revoked_leases {
            held_map.remove(&LeaseKey::from_held(*revoked));
        }

        let session = Self {
            volume_id,
            job_id,
            client_instance,
            snapshot_root: None,
            transport,
            next_seq: AtomicU64::new(initial_next_seq.max(1)),
            max_reconnect_retries,
            reopen_lock: Mutex::new(()),
            state: Mutex::new(SessionState {
                placement_epoch,
                session_id,
                leader_term,
                held_leases: held_map,
                pending_unacked: BTreeMap::new(),
                revoked_queue: Vec::new(),
            }),
        };
        Ok((session, revoked_leases))
    }

    /// Open a read-only session pinned to an immutable content-addressed `snapshot_root`.
    pub fn open_snapshot(
        volume_id: VolumeId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        snapshot_root: BlobId,
        transport: T,
        max_reconnect_retries: usize,
    ) -> Result<Self, VolumeClientError> {
        let client_instance = generate_client_instance();
        let resp = transport.send_request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSnapshotSession {
                volume_id,
                tenant_id: 0,
                job_id,
                placement_epoch,
                client_instance,
                snapshot_root,
            },
        })?;

        let (session_id, leader_term) = match resp {
            VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                ..
            } => (session_id, leader_term),
            _ => return Err(VolumeClientError::UnexpectedResponse("SessionOpened")),
        };

        Ok(Self {
            volume_id,
            job_id,
            client_instance,
            snapshot_root: Some(snapshot_root),
            transport,
            next_seq: AtomicU64::new(1),
            max_reconnect_retries,
            reopen_lock: Mutex::new(()),
            state: Mutex::new(SessionState {
                placement_epoch,
                session_id,
                leader_term,
                held_leases: BTreeMap::new(),
                pending_unacked: BTreeMap::new(),
                revoked_queue: Vec::new(),
            }),
        })
    }

    /// Return the pinned snapshot root if this session is a read-only snapshot session.
    pub const fn snapshot_root(&self) -> Option<BlobId> {
        self.snapshot_root
    }

    /// Snapshot current session identifiers and sequence state.
    pub fn info(&self) -> SessionInfo {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        SessionInfo {
            volume_id: self.volume_id,
            job_id: self.job_id,
            placement_epoch: st.placement_epoch,
            client_instance: self.client_instance,
            session_id: st.session_id,
            next_seq: self.next_seq.load(Ordering::Acquire),
            leader_term: st.leader_term,
        }
    }

    /// Client instance identifier bound to this session.
    pub const fn client_instance(&self) -> u64 {
        self.client_instance
    }

    /// Volume identifier bound to this session.
    pub const fn volume_id(&self) -> VolumeId {
        self.volume_id
    }

    /// Job identifier bound to this session.
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Reference to the underlying [`VolumeTransport`].
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Register or update an active file lease so it is re-presented on reconnect.
    /// Never regresses an already-tracked newer lease epoch for the same inode.
    pub fn track_file_lease(&self, inode: InodeId, mode: LeaseMode, epoch: LeaseEpoch) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            st.held_leases.get(&LeaseKey::File(inode)),
            Some(HeldLease::File { epoch: existing, .. }) if *existing > epoch
        ) {
            return;
        }
        st.held_leases.insert(
            LeaseKey::File(inode),
            HeldLease::File { inode, mode, epoch },
        );
    }

    /// Remove a released or revoked file lease from reconnect re-presentation.
    pub fn untrack_file_lease(&self, inode: InodeId) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.held_leases.remove(&LeaseKey::File(inode));
    }

    /// Remove a file lease from reconnect re-presentation if its tracked epoch is at most `epoch`.
    pub fn untrack_file_lease_epoch(&self, inode: InodeId, epoch: LeaseEpoch) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            st.held_leases.get(&LeaseKey::File(inode)),
            Some(HeldLease::File { epoch: e, .. }) if *e <= epoch
        ) {
            st.held_leases.remove(&LeaseKey::File(inode));
        }
    }

    /// Return the currently tracked file lease epoch for `inode`, if any.
    pub(crate) fn tracked_file_lease_epoch(&self, inode: InodeId) -> Option<LeaseEpoch> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.held_leases.get(&LeaseKey::File(inode)) {
            Some(HeldLease::File { epoch, .. }) => Some(*epoch),
            _ => None,
        }
    }

    /// Register or update an active directory lease so it is re-presented on reconnect.
    /// Never regresses an already-tracked newer lease epoch for the same directory.
    pub fn track_dir_lease(&self, dir_inode: InodeId, epoch: DirLeaseEpoch) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            st.held_leases.get(&LeaseKey::Dir(dir_inode)),
            Some(HeldLease::Dir { epoch: existing, .. }) if *existing > epoch
        ) {
            return;
        }
        st.held_leases.insert(
            LeaseKey::Dir(dir_inode),
            HeldLease::Dir { dir_inode, epoch },
        );
    }

    /// Remove a released or revoked directory lease from reconnect re-presentation.
    pub fn untrack_dir_lease(&self, dir_inode: InodeId) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.held_leases.remove(&LeaseKey::Dir(dir_inode));
    }

    /// Remove a directory lease from reconnect re-presentation if its tracked epoch is at most `epoch`.
    pub fn untrack_dir_lease_epoch(&self, dir_inode: InodeId, epoch: DirLeaseEpoch) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            st.held_leases.get(&LeaseKey::Dir(dir_inode)),
            Some(HeldLease::Dir { epoch: e, .. }) if *e <= epoch
        ) {
            st.held_leases.remove(&LeaseKey::Dir(dir_inode));
        }
    }

    /// Remove any unacknowledged `ReleaseLease` RPCs matching `(inode, epoch)` once that
    /// release has been confirmed by a subsequent retry (`Unit` or stale epoch).
    pub(crate) fn clear_pending_file_release(&self, inode: InodeId, epoch: LeaseEpoch) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_unacked.retain(|_, req| {
            !matches!(
                req,
                VolumeRequest::ReleaseLease { inode: i, epoch: e } if *i == inode && *e == epoch
            )
        });
    }

    /// Remove any unacknowledged `ReleaseDirLease` RPCs matching `(dir_inode, epoch)` once
    /// that release has been confirmed by a subsequent retry (`Unit` or stale epoch).
    pub(crate) fn clear_pending_dir_release(&self, dir_inode: InodeId, epoch: DirLeaseEpoch) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_unacked.retain(|_, req| {
            !matches!(
                req,
                VolumeRequest::ReleaseDirLease { dir_inode: d, epoch: e }
                    if *d == dir_inode && *e == epoch
            )
        });
    }

    /// Snapshot all currently tracked held leases.
    pub fn held_leases(&self) -> Vec<HeldLease> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.held_leases.values().copied().collect()
    }

    /// Returns `true` if this session currently tracks any held file/directory lease or has an
    /// unacknowledged lease acquire/release RPC in flight or awaiting reconnect replay.
    pub fn has_held_or_pending_lease(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.held_leases.is_empty()
            || st.pending_unacked.values().any(|req| {
                matches!(
                    req,
                    VolumeRequest::AcquireLease { .. }
                        | VolumeRequest::AcquireDirLease { .. }
                        | VolumeRequest::ReleaseLease { .. }
                        | VolumeRequest::ReleaseDirLease { .. }
                )
            })
    }

    /// Sequence numbers of calls currently unacknowledged (pending replay on reconnect).
    pub fn pending_unacked_seqs(&self) -> Vec<u64> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_unacked.keys().copied().collect()
    }

    /// Drain any leases reported as revoked by the service during automatic reconnects.
    pub fn drain_revoked_leases(&self) -> Vec<HeldLease> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut st.revoked_queue)
    }

    /// Drain pushed recall notices from the underlying transport.
    pub fn drain_transport_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        self.transport.drain_recalls()
    }

    /// Issue a stateful/mutating RPC with a freshly allocated monotonic `seq: u64`.
    ///
    /// If the transport reports a transient disconnect or stale session (relay restart or
    /// leader failover), opens a fresh session re-presenting held leases and retries the
    /// exact same request with the exact same `seq` for idempotent, exactly-once execution.
    pub fn call(&self, request: VolumeRequest) -> Result<VolumeResponse, VolumeClientError> {
        self.call_reporting_disconnect(request).0
    }

    /// Issue a stateful/mutating RPC and report whether it was removed from `pending_unacked`
    /// after at least one earlier attempt ended in a transient disconnect (`Disconnected` or
    /// `StaleSession`).
    pub(crate) fn call_reporting_disconnect(
        &self,
        request: VolumeRequest,
    ) -> (Result<VolumeResponse, VolumeClientError>, bool) {
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel);
        self.call_with_seq(seq, request)
    }

    /// Issue a request using an explicit sequence number (internal helper for idempotent retry).
    ///
    /// When `seq > 0`, records `(seq, request)` in `pending_unacked` across transient disconnects
    /// for replay on `reconnect`. When `seq == 0`, sends untracked (still retrying transient
    /// disconnects within the current epoch, never kept in `pending_unacked` for replay).
    ///
    /// Returns `(result, dropped_after_disconnect)` where `dropped_after_disconnect` is `true`
    /// iff `seq` was removed from `pending_unacked` (or an untracked call finished) after at
    /// least one prior attempt failed with a transient disconnect.
    fn call_with_seq(
        &self,
        seq: u64,
        request: VolumeRequest,
    ) -> (Result<VolumeResponse, VolumeClientError>, bool) {
        if seq > 0 {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending_unacked.insert(seq, request.clone());
        }

        let mut attempt = 0usize;
        loop {
            let session_id = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.session_id
            };

            let res = self.transport.send_request(VolumeRequestEnvelope {
                session_id,
                seq,
                request: request.clone(),
            });

            match res {
                Ok(resp) => {
                    if seq > 0 {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                    }
                    return (Ok(resp), attempt > 0);
                }
                Err(err) if err.is_transient_disconnect() => {
                    if attempt >= self.max_reconnect_retries {
                        // When `seq > 0`, leave `(seq, request)` in `pending_unacked` so a
                        // subsequent explicit `reconnect(new_epoch)` can replay it with the same `seq`.
                        return (Err(err), false);
                    }
                    attempt += 1;
                    // Attempt automatic reopen at the current placement epoch.
                    let reopen_res = self.reopen_if_unchanged(session_id);
                    if let Err(reopen_err) = reopen_res
                        && attempt >= self.max_reconnect_retries
                    {
                        return (Err(reopen_err), false);
                    }
                }
                Err(err) => {
                    if seq > 0 {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                    }
                    return (Err(err), attempt > 0);
                }
            }
        }
    }

    /// Re-open a session at the current placement epoch if another thread has not already
    /// moved past `failed_session_id`.
    fn reopen_if_unchanged(&self, failed_session_id: SessionId) -> Result<(), VolumeClientError> {
        let _reopen_guard = self.reopen_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (placement_epoch, held_leases) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.session_id != failed_session_id {
                return Ok(());
            }
            (
                st.placement_epoch,
                st.held_leases.values().copied().collect::<Vec<_>>(),
            )
        };

        let request = match self.snapshot_root {
            Some(snapshot_root) => VolumeRequest::OpenSnapshotSession {
                volume_id: self.volume_id,
                tenant_id: 0,
                job_id: self.job_id,
                placement_epoch,
                client_instance: self.client_instance,
                snapshot_root,
            },
            None => VolumeRequest::OpenSession {
                volume_id: self.volume_id,
                tenant_id: 0,
                job_id: self.job_id,
                placement_epoch,
                client_instance: self.client_instance,
                held_leases,
            },
        };
        let resp = self.transport.send_request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request,
        })?;

        let (new_session_id, new_leader_term, revoked_leases) = match resp {
            VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                revoked_leases,
            } => (session_id, leader_term, revoked_leases),
            _ => return Err(VolumeClientError::UnexpectedResponse("SessionOpened")),
        };

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session_id = new_session_id;
        st.leader_term = new_leader_term;
        for revoked in revoked_leases {
            let key = LeaseKey::from_held(revoked);
            if st.held_leases.get(&key) == Some(&revoked) {
                st.held_leases.remove(&key);
            }
            st.revoked_queue.push(revoked);
        }
        Ok(())
    }

    /// Explicitly reconnect the session at `new_epoch` (after live move, resume, relay
    /// restart, or leader change).
    ///
    /// Opens a fresh session with `new_epoch`, re-presents all tracked held leases,
    /// reconciles any leases reported revoked by the service, and replays every
    /// unacknowledged call in sequence order using its original `seq`.
    pub fn reconnect(
        &self,
        new_epoch: PlacementEpoch,
    ) -> Result<ReconnectOutcome, VolumeClientError> {
        self.reconnect_with_acquire_outcomes(new_epoch, |_| {})
            .map(|(outcome, _)| outcome)
    }

    pub(crate) fn reconnect_with_acquire_outcomes(
        &self,
        new_epoch: PlacementEpoch,
        mut on_possible_orphan: impl FnMut(ReplayedAcquireTarget),
    ) -> Result<(ReconnectOutcome, Vec<ReplayedAcquireTarget>), VolumeClientError> {
        let (new_session_id, new_leader_term, revoked_leases, pending_to_replay) = {
            let _reopen_guard = self.reopen_lock.lock().unwrap_or_else(|e| e.into_inner());
            let held_leases = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if new_epoch < st.placement_epoch {
                    return Err(VolumeClientError::StalePlacementEpoch {
                        current: st.placement_epoch,
                        offered: new_epoch,
                    });
                }
                st.held_leases.values().copied().collect::<Vec<_>>()
            };

            let request = match self.snapshot_root {
                Some(snapshot_root) => VolumeRequest::OpenSnapshotSession {
                    volume_id: self.volume_id,
                    tenant_id: 0,
                    job_id: self.job_id,
                    placement_epoch: new_epoch,
                    client_instance: self.client_instance,
                    snapshot_root,
                },
                None => VolumeRequest::OpenSession {
                    volume_id: self.volume_id,
                    tenant_id: 0,
                    job_id: self.job_id,
                    placement_epoch: new_epoch,
                    client_instance: self.client_instance,
                    held_leases,
                },
            };
            let resp = self.transport.send_request(VolumeRequestEnvelope {
                session_id: 0,
                seq: 0,
                request,
            })?;

            let (new_session_id, new_leader_term, revoked_leases) = match resp {
                VolumeResponse::SessionOpened {
                    session_id,
                    leader_term,
                    revoked_leases,
                } => (session_id, leader_term, revoked_leases),
                _ => return Err(VolumeClientError::UnexpectedResponse("SessionOpened")),
            };

            let pending_to_replay: Vec<(u64, VolumeRequest)> = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.placement_epoch = new_epoch;
                st.session_id = new_session_id;
                st.leader_term = new_leader_term;
                for revoked in &revoked_leases {
                    let key = LeaseKey::from_held(*revoked);
                    if st.held_leases.get(&key) == Some(revoked) {
                        st.held_leases.remove(&key);
                    }
                }
                st.pending_unacked
                    .iter()
                    .map(|(&seq, req)| (seq, req.clone()))
                    .collect()
            };
            (
                new_session_id,
                new_leader_term,
                revoked_leases,
                pending_to_replay,
            )
        };

        // Replay unacknowledged calls in ascending sequence order with their exact original `seq`.
        let mut replayed = Vec::with_capacity(pending_to_replay.len());
        let mut granted_acquires = Vec::new();
        for (seq, req) in pending_to_replay {
            let replay_res = self.transport.send_request(VolumeRequestEnvelope {
                session_id: new_session_id,
                seq,
                request: req.clone(),
            });
            match &replay_res {
                Ok(resp) => match (&req, resp) {
                    (
                        VolumeRequest::AcquireLease { inode, mode },
                        VolumeResponse::LeaseGranted { epoch, .. },
                    ) => {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                        let should_insert = match st.held_leases.get(&LeaseKey::File(*inode)) {
                            Some(HeldLease::File { epoch: cur, .. }) => *cur < *epoch,
                            _ => true,
                        };
                        if should_insert {
                            st.held_leases.insert(
                                LeaseKey::File(*inode),
                                HeldLease::File {
                                    inode: *inode,
                                    mode: *mode,
                                    epoch: *epoch,
                                },
                            );
                        }
                        granted_acquires.push(ReplayedAcquireTarget::File(*inode));
                    }
                    (
                        VolumeRequest::AcquireDirLease { dir_inode, .. },
                        VolumeResponse::DirLeaseGranted { epoch, .. },
                    ) => {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                        let should_insert = match st.held_leases.get(&LeaseKey::Dir(*dir_inode)) {
                            Some(HeldLease::Dir { epoch: cur, .. }) => *cur < *epoch,
                            _ => true,
                        };
                        if should_insert {
                            st.held_leases.insert(
                                LeaseKey::Dir(*dir_inode),
                                HeldLease::Dir {
                                    dir_inode: *dir_inode,
                                    epoch: *epoch,
                                },
                            );
                        }
                        granted_acquires.push(ReplayedAcquireTarget::Dir(*dir_inode));
                    }
                    (VolumeRequest::AcquireLease { inode, .. }, _) => {
                        // Any non-grant answer (including LeasePendingRecall) after an earlier
                        // disconnect leaves the original attempt's outcome unknown; record as a
                        // possible orphan BEFORE removing `seq` from `pending_unacked`.
                        on_possible_orphan(ReplayedAcquireTarget::File(*inode));
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                    }
                    (VolumeRequest::AcquireDirLease { dir_inode, .. }, _) => {
                        on_possible_orphan(ReplayedAcquireTarget::Dir(*dir_inode));
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                    }
                    _ => {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending_unacked.remove(&seq);
                    }
                },
                Err(err) if !err.is_transient_disconnect() => {
                    // Any non-disconnect error on a replayed acquire leaves the earlier
                    // attempt's outcome unknown; record BEFORE removing `seq`.
                    match &req {
                        VolumeRequest::AcquireLease { inode, .. } => {
                            on_possible_orphan(ReplayedAcquireTarget::File(*inode));
                        }
                        VolumeRequest::AcquireDirLease { dir_inode, .. } => {
                            on_possible_orphan(ReplayedAcquireTarget::Dir(*dir_inode));
                        }
                        _ => {}
                    }
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.pending_unacked.remove(&seq);
                }
                Err(_) => {
                    // Transient disconnect during replay: leave unacked for next reconnect.
                }
            }
            replayed.push((seq, replay_res));
        }

        Ok((
            ReconnectOutcome {
                session_id: new_session_id,
                placement_epoch: new_epoch,
                leader_term: new_leader_term,
                revoked_leases,
                replayed,
            },
            granted_acquires,
        ))
    }

    /// Announce a planned pause (e.g. snapshot or live migration freeze) so the volume
    /// service excuses silence until `until_unix_ms`.
    ///
    /// Sent untracked (`seq = 0`, active `session_id`) so it is never kept in `pending_unacked`
    /// for replay after a newer-epoch `reconnect` ends the pause.
    pub fn announce_pause(&self, until_unix_ms: u64) -> Result<(), VolumeClientError> {
        let resp = self
            .call_with_seq(
                0,
                VolumeRequest::AnnouncePause {
                    job_id: self.job_id,
                    until_unix_ms,
                },
            )
            .0?;
        match resp {
            VolumeResponse::Unit => Ok(()),
            _ => Err(VolumeClientError::UnexpectedResponse("Unit")),
        }
    }

    /// Long-poll the volume service for pending recall notices up to `timeout_ms`.
    pub fn wait_recalls(&self, timeout_ms: u32) -> Result<Vec<RecallNotice>, VolumeClientError> {
        let resp = self
            .call_with_seq(
                0,
                VolumeRequest::WaitRecalls {
                    volume_id: self.volume_id,
                    job_id: self.job_id,
                    timeout_ms,
                },
            )
            .0?;
        match resp {
            VolumeResponse::Recalls { notices } => Ok(notices),
            _ => Err(VolumeClientError::UnexpectedResponse("Recalls")),
        }
    }
}
