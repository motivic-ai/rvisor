//! Fenced snapshot request handling, concurrency gating, and post-commit hooks.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, ExitReason, JobRuntime, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotResponse,
    SnapshotStatus, WorkerId, WorkerMessage,
};

use crate::exposure::{SnapshotTask, is_not_checkpointable_error, warden_snapshot_timeout};
use crate::hooks::SnapshotCommitEvent;
use crate::supervisor::SandboxControl;
use crate::wire::FrameWriter;

use super::inbound::Peer;
use super::shared::{WorkerShared, is_valid_snapshot_manifest};
use super::{MAX_CONCURRENT_SNAPSHOTS, STOP_EXIT_WAIT};

pub(super) struct SnapshotSlotGuard(Arc<WorkerShared>);

impl Drop for SnapshotSlotGuard {
    fn drop(&mut self) {
        self.0.in_flight_snapshots.fetch_sub(1, Ordering::AcqRel);
        self.0.notify_lease_updated();
    }
}

pub(super) fn try_acquire_snapshot_slot(shared: &Arc<WorkerShared>) -> Option<SnapshotSlotGuard> {
    try_acquire_snapshot_slot_below(shared, MAX_CONCURRENT_SNAPSHOTS)
}

pub(super) fn try_acquire_snapshot_slot_below(
    shared: &Arc<WorkerShared>,
    cap: usize,
) -> Option<SnapshotSlotGuard> {
    let mut cur = shared.in_flight_snapshots.load(Ordering::Acquire);
    while cur < cap {
        match shared.in_flight_snapshots.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(SnapshotSlotGuard(Arc::clone(shared))),
            Err(observed) => cur = observed,
        }
    }
    None
}

pub(super) enum SnapshotLookup {
    Immediate(SnapshotStatus, String),
    Execute {
        worker_id: WorkerId,
        req: SnapshotRequest,
        dirty_bytes: u64,
        control: Arc<SandboxControl>,
        timeout: Duration,
        is_vivid: bool,
        vivid_cpu_tag: Option<String>,
    },
}

pub(super) fn lookup_snapshot_request(
    shared: &WorkerShared,
    mut req: SnapshotRequest,
    peer: Peer,
) -> io::Result<SnapshotLookup> {
    let not_found =
        || SnapshotLookup::Immediate(SnapshotStatus::NotFound, "sandbox not found".into());
    if peer == Peer::Remote && shared.peer_key.is_none() {
        return Ok(not_found());
    }
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if peer != Peer::ControlPlane && req.lease_term != state.lease_term {
        Ok(not_found())
    } else if state.shutdown
        || state.self_fenced
        || req.lease_term != state.lease_term
        || state.lease_expired(now)
        || req.leader_term < state.highest_leader_term
    {
        Ok(SnapshotLookup::Immediate(
            SnapshotStatus::StaleTerm,
            if state.shutdown {
                "worker shutting down".into()
            } else {
                "stale lease or leader term".into()
            },
        ))
    } else {
        if peer == Peer::ControlPlane && req.leader_term > state.highest_leader_term {
            let prev = state.highest_leader_term;
            state.highest_leader_term = req.leader_term;
            if let Err(err) = shared.persist_locked(&state) {
                state.highest_leader_term = prev;
                return Err(err);
            }
        }

        if let Some(entry) = state.sandboxes.get(&req.job_id) {
            if entry.record.epoch != req.epoch {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::StaleTerm,
                    "stale placement epoch".into(),
                ))
            } else if entry.record.is_image_build {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::Failed,
                    "an image build job has no snapshot".into(),
                ))
            } else if entry.record.runtime == JobRuntime::Bare {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::Failed,
                    "a bare job has no snapshot".into(),
                ))
            } else if matches!(req.mode, SnapshotMode::Move | SnapshotMode::Stop)
                && !entry.is_checkpointable
            {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::Failed,
                    "NotCheckpointable: sandbox is not checkpointable".into(),
                ))
            } else if !entry.control.is_alive() {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::AlreadyExited,
                    "sandbox is already exiting".into(),
                ))
            } else {
                if entry.has_gpu
                    && matches!(req.mode, SnapshotMode::Move | SnapshotMode::Stop)
                    && !req.parts.contains(SnapshotParts::GPU)
                {
                    req.parts = req.parts.union(SnapshotParts::FULL_GPU);
                }
                let dirty_bytes = state.exposure.job_exposure_bytes(req.job_id);
                let timeout = warden_snapshot_timeout(entry.has_gpu, entry.gpu_vram_mib);
                let is_vivid = entry.record.runtime == JobRuntime::Vivid;
                let vivid_cpu_tag = entry.vivid_cpu_tag.clone();
                Ok(SnapshotLookup::Execute {
                    worker_id: state.worker_id,
                    req,
                    dirty_bytes,
                    control: Arc::clone(&entry.control),
                    timeout,
                    is_vivid,
                    vivid_cpu_tag,
                })
            }
        } else if let Some(&exited_epoch) = state.exited_sandboxes.get(&req.job_id) {
            if exited_epoch == req.epoch {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::AlreadyExited,
                    "sandbox already exited".into(),
                ))
            } else {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::StaleTerm,
                    "stale placement epoch".into(),
                ))
            }
        } else {
            Ok(not_found())
        }
    }
}

/// A snapshot from an inbound peer is authorized by `inbound_peer_authorized` before dispatch
/// (HMAC-SHA256 when `--peer-key-file` is set, loopback-only otherwise; issue #419).
/// An inbound peer never raises the leader term, and a wrong lease term reads as an unknown job.
pub(super) fn handle_snapshot_request(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    req: SnapshotRequest,
    peer: Peer,
) -> io::Result<()> {
    let lookup = lookup_snapshot_request(shared, req, peer)?;

    match lookup {
        SnapshotLookup::Immediate(status, message) => {
            let resp = SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message,
                vivid_cpu_tag: None,
                vivid_machine_view_digest: [0; 32],
            };
            let _ = writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
        }
        SnapshotLookup::Execute {
            worker_id,
            req,
            dirty_bytes,
            control,
            timeout,
            is_vivid,
            vivid_cpu_tag,
        } => {
            let Some(slot_guard) = try_acquire_snapshot_slot(shared) else {
                let resp = SnapshotResponse {
                    job_id: req.job_id,
                    epoch: req.epoch,
                    status: SnapshotStatus::Failed,
                    captured_parts: SnapshotParts::NONE,
                    manifest: BlobId::ZERO,
                    dirty_bytes: 0,
                    message: "too many concurrent snapshots".into(),
                    vivid_cpu_tag: None,
                    vivid_machine_view_digest: [0; 32],
                };
                let _ = writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
                return Ok(());
            };

            // Execute snapshot I/O off the control-plane read loop so lease
            // renewals, terminates, and cancellations remain non-blocking.
            let exec_shared = Arc::clone(shared);
            let exec_writer = Arc::clone(writer);
            let thread_name = format!("snap-{}-{}", req.job_id.shard, req.job_id.sequence);
            match thread::Builder::new().name(thread_name).spawn(move || {
                let _slot = slot_guard;
                let resp = execute_snapshot_fenced(
                    &exec_shared,
                    worker_id,
                    req,
                    dirty_bytes,
                    &control,
                    timeout,
                    is_vivid,
                    vivid_cpu_tag,
                );
                let _ = exec_writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
            }) {
                Ok(handle) => shared.track_session_thread(handle),
                Err(err) => {
                    let resp = SnapshotResponse {
                        job_id: req.job_id,
                        epoch: req.epoch,
                        status: SnapshotStatus::Failed,
                        captured_parts: SnapshotParts::NONE,
                        manifest: BlobId::ZERO,
                        dirty_bytes: 0,
                        message: format!("failed to spawn snapshot executor: {err}"),
                        vivid_cpu_tag: None,
                        vivid_machine_view_digest: [0; 32],
                    };
                    let _ = writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn invoke_snapshot_committed_hook(shared: &WorkerShared, event: SnapshotCommitEvent) {
    if let Some(ref hook) = shared.snapshot_committed_hook
        && catch_unwind(AssertUnwindSafe(|| {
            hook.on_snapshot_committed(event);
        }))
        .is_err()
    {
        eprintln!(
            "rvisor-worker: SnapshotCommittedHook panicked for job {} snapshot_id={}",
            event.job_id, event.snapshot_id
        );
    }
}

fn read_vivid_manifest_view_digest(shared: &WorkerShared, manifest: BlobId) -> [u8; 32] {
    // `RVVM0001` binary layout (`rvisor-vivid/src/monitor/snapshot_manifest.rs`):
    // magic(8) + version(4, LE u32 == 1) + arch(1) + parts(2) + ram_bytes(8) + vcpus(1)
    // = 24 bytes before the 32-byte `machine_view_digest` at `[24..56]`.
    if let Ok(store) = rvisor_blob::LocalDirStore::open(&shared.blob_dir)
        && let Ok(bytes) = rvisor_blob::BlobStore::get(&store, &manifest)
        && bytes.len() >= 56
        && &bytes[..8] == b"RVVM0001"
        && u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) == 1
        && let Ok(digest) = <[u8; 32]>::try_from(&bytes[24..56])
    {
        return digest;
    }
    shared
        .vivid()
        .map(|m| m.machine_view_digest())
        .unwrap_or([0; 32])
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_snapshot_fenced(
    shared: &WorkerShared,
    worker_id: WorkerId,
    req: SnapshotRequest,
    dirty_bytes: u64,
    control: &SandboxControl,
    timeout: Duration,
    is_vivid: bool,
    vivid_cpu_tag: Option<String>,
) -> SnapshotResponse {
    if !control.is_alive() {
        return SnapshotResponse {
            job_id: req.job_id,
            epoch: req.epoch,
            status: SnapshotStatus::AlreadyExited,
            captured_parts: SnapshotParts::NONE,
            manifest: BlobId::ZERO,
            dirty_bytes: 0,
            message: "sandbox exited before snapshot started".into(),
            vivid_cpu_tag: None,
            vivid_machine_view_digest: [0; 32],
        };
    }

    match shared.snapshot_backend.execute_snapshot(SnapshotTask {
        worker_id,
        job_id: req.job_id,
        epoch: req.epoch,
        mode: req.mode,
        parts: req.parts,
        dirty_bytes,
        blob_dir: &shared.blob_dir,
        warden: control,
        timeout,
    }) {
        Ok(exec) => {
            // Reject malformed backend results before mutating exposure or notifying hooks.
            if !is_valid_snapshot_manifest(exec.manifest) || exec.captured_parts.validate().is_err()
            {
                return SnapshotResponse {
                    job_id: req.job_id,
                    epoch: req.epoch,
                    status: SnapshotStatus::Failed,
                    captured_parts: SnapshotParts::NONE,
                    manifest: BlobId::ZERO,
                    dirty_bytes: 0,
                    message: "snapshot backend produced invalid manifest or captured_parts".into(),
                    vivid_cpu_tag: None,
                    vivid_machine_view_digest: [0; 32],
                };
            }

            // Re-verify worker shutdown, fencing, lease/leader terms, and sandbox liveness
            // after snapshot execution before mutating exposure or stopping the sandbox.
            let post_check = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if state.shutdown
                    || state.self_fenced
                    || req.lease_term != state.lease_term
                    || state.lease_expired(now)
                    || req.leader_term < state.highest_leader_term
                {
                    Err((
                        SnapshotStatus::StaleTerm,
                        if state.shutdown {
                            "worker shutting down while snapshot was in flight".into()
                        } else {
                            "worker fenced while snapshot was in flight".into()
                        },
                    ))
                } else if let Some(entry) = state.sandboxes.get(&req.job_id) {
                    if entry.record.epoch != req.epoch {
                        Err((
                            SnapshotStatus::StaleTerm,
                            "placement epoch changed while snapshot was in flight".into(),
                        ))
                    } else if !entry.control.is_alive() {
                        Err((
                            SnapshotStatus::AlreadyExited,
                            "sandbox exited while snapshot was in flight".into(),
                        ))
                    } else {
                        state.exposure.record_snapshot_committed(
                            req.job_id,
                            req.mode,
                            exec.uploaded_bytes,
                            exec.elapsed,
                            now,
                        );
                        Ok(())
                    }
                } else if let Some(&exited_epoch) = state.exited_sandboxes.get(&req.job_id) {
                    if exited_epoch == req.epoch {
                        Err((
                            SnapshotStatus::AlreadyExited,
                            "sandbox exited while snapshot was in flight".into(),
                        ))
                    } else {
                        Err((
                            SnapshotStatus::StaleTerm,
                            "placement epoch changed while snapshot was in flight".into(),
                        ))
                    }
                } else {
                    Err((
                        SnapshotStatus::NotFound,
                        "sandbox removed while snapshot was in flight".into(),
                    ))
                }
            };

            match post_check {
                Ok(()) => {
                    // Notify SnapshotCommittedHook strictly on Committed, right here on the
                    // off-loop snapshot worker thread (never holding state mutex or blocking
                    // the control-plane read loop), BEFORE terminating a `Stop` sandbox or
                    // sending `SnapshotResponse` so downstream registries observe the commit
                    // before the job's exit is recorded or callers act on the manifest. The
                    // warden ends a stopped sandbox by itself after its hold, so the manifest
                    // is attached to the exit first and the record waits for the hook. Guarded
                    // with `catch_unwind` so a panicking hook never skips `Stop` termination.
                    let event = SnapshotCommitEvent {
                        job_id: req.job_id,
                        snapshot_id: shared.next_snapshot_id(),
                        epoch: req.epoch,
                        mode: req.mode,
                        manifest_blob_id: exec.manifest,
                        captured_parts: exec.captured_parts,
                        duration_ms: u64::try_from(exec.elapsed.as_millis()).unwrap_or(u64::MAX),
                    };
                    let stop = matches!(req.mode, SnapshotMode::Stop | SnapshotMode::Move);
                    let stopping = stop && control.begin_stop(exec.manifest);
                    invoke_snapshot_committed_hook(shared, event);
                    if stop {
                        let exit = if stopping && control.finish_stop() {
                            control
                                .wait_exited(STOP_EXIT_WAIT)
                                .or_else(|| control.abandon_stop(STOP_EXIT_WAIT))
                        } else {
                            Some(ExitReason::Killed)
                        };
                        match exit {
                            Some(ExitReason::Moved) => {}
                            Some(reason) => {
                                return SnapshotResponse {
                                    job_id: req.job_id,
                                    epoch: req.epoch,
                                    status: SnapshotStatus::AlreadyExited,
                                    captured_parts: SnapshotParts::NONE,
                                    manifest: BlobId::ZERO,
                                    dirty_bytes: 0,
                                    message: format!(
                                        "sandbox exited or was terminated ({reason:?}) before the stop"
                                    ),
                                    vivid_cpu_tag: None,
                                    vivid_machine_view_digest: [0; 32],
                                };
                            }
                            None => {
                                return SnapshotResponse {
                                    job_id: req.job_id,
                                    epoch: req.epoch,
                                    status: SnapshotStatus::Failed,
                                    captured_parts: SnapshotParts::NONE,
                                    manifest: BlobId::ZERO,
                                    dirty_bytes: 0,
                                    message: format!(
                                        "sandbox did not exit within {STOP_EXIT_WAIT:?} of the stop"
                                    ),
                                    vivid_cpu_tag: None,
                                    vivid_machine_view_digest: [0; 32],
                                };
                            }
                        }
                    }
                    let (resp_vivid_cpu_tag, resp_vivid_machine_view_digest) = if is_vivid {
                        (
                            vivid_cpu_tag,
                            read_vivid_manifest_view_digest(shared, exec.manifest),
                        )
                    } else {
                        (None, [0; 32])
                    };
                    SnapshotResponse {
                        job_id: req.job_id,
                        epoch: req.epoch,
                        status: SnapshotStatus::Committed,
                        captured_parts: exec.captured_parts,
                        manifest: exec.manifest,
                        dirty_bytes: exec.cleared_dirty_bytes,
                        message: exec.message,
                        vivid_cpu_tag: resp_vivid_cpu_tag,
                        vivid_machine_view_digest: resp_vivid_machine_view_digest,
                    }
                }
                Err((status, message)) => SnapshotResponse {
                    job_id: req.job_id,
                    epoch: req.epoch,
                    status,
                    captured_parts: SnapshotParts::NONE,
                    manifest: BlobId::ZERO,
                    dirty_bytes: 0,
                    message,
                    vivid_cpu_tag: None,
                    vivid_machine_view_digest: [0; 32],
                },
            }
        }
        Err(err) => {
            if is_not_checkpointable_error(&err) {
                shared.set_job_checkpointable(req.job_id, false);
            }
            SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status: SnapshotStatus::Failed,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message: err,
                vivid_cpu_tag: None,
                vivid_machine_view_digest: [0; 32],
            }
        }
    }
}
