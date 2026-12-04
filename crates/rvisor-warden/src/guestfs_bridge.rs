//! `/run/rvisor` guest transaction & signal bridge for `rvisor-warden` (Step 8 / S8).
//!
//! Connects [`rvisor_warden_guestfs::GuestFs`] to [`crate::runtime::LiveSnapshotter`] and
//! [`rvisor_kernel_task::TaskTables`]:
//! - [`WardenGuestTxBackend`] handles guest writes to `/run/rvisor/snapshot` and
//!   `/run/rvisor/fork` without ever invoking stop-the-world on the calling guest vCPU thread
//!   (avoiding STW self-deadlock). Snapshot requests are dispatched over a bounded channel to
//!   a dedicated non-registered worker thread (`warden-guestfs-tx`), which skips already-closed
//!   transactions, coalesces concurrently queued snapshot requests into a single
//!   [`LiveSnapshotter::snapshot_live`] call, and resolves each still-pending transaction with
//!   the committed manifest `BlobId` (or structured error).
//! - [`WardenGuestSignalSink`] implements [`GuestSignalSink`] so `resumed`, `cloned`,
//!   and `maintenance` events automatically queue catchable signals registered via
//!   `/run/rvisor/signal` using [`TaskTables::queue_group_signal`] and kick the target
//!   thread group's vCPUs.
//!   `/run/rvisor/*` open FDs, signal registrations, active holds, and pending
//!   transactions are persisted in `SnapshotManifest::guestfs_state` across restore/clone
//!   (Issue #659).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak, mpsc};
use std::thread::{self, JoinHandle};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SigInfo};
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_sys::VcpuRegistry;
use rvisor_kernel_table::{Handle, QuiescenceDomain, held_lock_count};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_guestfs::{
    EventKey, FnTxBackend, GuestFs, GuestSignalSink, GuestTxBackend, SnapshotTxRequest, TxOutcome,
    TxRequest, TxResponse, TxSubmission,
};
use rvisor_warden_snapshot::{CaptureOptions, SnapshotError, SnapshotMode};

use crate::error::WardenError;
use crate::runtime::LiveSnapshotter;

/// Bounded capacity for pending guest-initiated snapshot requests.
const TX_QUEUE_CAPACITY: usize = 16;

/// Optional callback invoked when a guest writes to `/run/rvisor/fork`.
///
/// **Safety / concurrency contract:** This callback runs synchronously on the calling
/// guest vCPU thread while that thread holds an `OnlinePin` in `QuiescenceDomain`.
/// Implementations **MUST NOT** block indefinitely or initiate stop-the-world (STW),
/// which would self-deadlock the calling vCPU.
pub type ForkTxHandler = Arc<dyn Fn(TxSubmission) -> Result<TxOutcome, Errno> + Send + Sync>;

/// Encode a 33-byte [`BlobId`] (`[tag, digest[0..32]]`) as 66 lowercase hex characters.
pub fn format_blob_id_hex(id: &BlobId) -> String {
    rvisor_blob::hex_encode(&id.to_bytes())
}

/// Decode a 66-character hex string produced by [`format_blob_id_hex`] back into a [`BlobId`].
pub fn parse_blob_id_hex(hex: &str) -> Option<BlobId> {
    let raw = hex.trim().as_bytes();
    if raw.len() != BlobId::WIRE_LEN * 2 {
        return None;
    }
    let mut out = [0u8; BlobId::WIRE_LEN];
    let (chunks, _) = raw.as_chunks::<2>();
    for (i, &[hi_b, lo_b]) in chunks.iter().enumerate() {
        let hi = decode_hex_nibble(hi_b)?;
        let lo = decode_hex_nibble(lo_b)?;
        out[i] = (hi << 4) | lo;
    }
    Some(BlobId::from_bytes(out))
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

struct SnapshotTxJob {
    tx_gen: u64,
    mode: SnapshotMode,
}

#[derive(Default)]
struct ReplayDedup {
    replay_started: bool,
    replay_done: bool,
    claimed_by_submit: HashSet<u64>,
    claimed_by_replay: HashSet<u64>,
}

/// Non-blocking [`GuestTxBackend`] bridging `/run/rvisor/snapshot` and `/run/rvisor/fork`
/// onto a dedicated worker thread outside guest vCPU quiescence registration.
///
/// Open `/run/rvisor/*` FDs (including in-flight `/run/rvisor/snapshot` transaction FDs),
/// `/run/rvisor/signal` registrations, and `/run/rvisor/hold` records are serialized into
/// `SnapshotManifest::guestfs_state` and restored at their original FD numbers on
/// resume/clone (Issue #659).
pub struct WardenGuestTxBackend {
    tx: Mutex<Option<mpsc::SyncSender<SnapshotTxJob>>>,
    shutdown: Arc<AtomicBool>,
    fork_handler: RwLock<Option<ForkTxHandler>>,
    last_manifest_id: Arc<Mutex<Option<BlobId>>>,
    replay_dedup: Mutex<ReplayDedup>,
}

impl WardenGuestTxBackend {
    /// Construct a [`WardenGuestTxBackend`] and spawn its dedicated non-registered
    /// snapshot worker thread (`warden-guestfs-tx`).
    ///
    /// Callers that install the returned backend via `GuestFs::set_tx_backend` should
    /// invoke [`Self::dispatch_pending`] once immediately afterward so pre-existing
    /// pending transactions are dispatched and replay deduplication bookkeeping is
    /// finalized.
    pub fn spawn(
        guestfs: Weak<GuestFs>,
        snapshotter: LiveSnapshotter,
        store: Arc<dyn BlobStore>,
        arch: HostArch,
        job_id: JobId,
        exited: Arc<AtomicBool>,
        fork_handler: Option<ForkTxHandler>,
    ) -> Result<(Arc<Self>, WardenGuestTxHandle), WardenError> {
        let (tx, rx) = mpsc::sync_channel::<SnapshotTxJob>(TX_QUEUE_CAPACITY);
        let shutdown = Arc::new(AtomicBool::new(false));
        let last_manifest_id = Arc::new(Mutex::new(None));

        let worker_shutdown = Arc::clone(&shutdown);
        let worker_last = Arc::clone(&last_manifest_id);
        let worker_guestfs = guestfs.clone();
        let worker = thread::Builder::new()
            .name("warden-guestfs-tx".into())
            .spawn(move || {
                run_tx_worker(
                    rx,
                    worker_guestfs,
                    snapshotter,
                    store,
                    arch,
                    job_id,
                    worker_shutdown,
                    exited,
                    worker_last,
                );
            })
            .map_err(WardenError::ThreadSpawn)?;

        let backend = Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            shutdown: Arc::clone(&shutdown),
            fork_handler: RwLock::new(fork_handler),
            last_manifest_id: Arc::clone(&last_manifest_id),
            replay_dedup: Mutex::new(ReplayDedup::default()),
        });
        let handle = WardenGuestTxHandle {
            guestfs,
            backend: Arc::clone(&backend),
            worker: Some(worker),
        };
        Ok((backend, handle))
    }

    /// Install or replace the optional `/run/rvisor/fork` handler callback.
    pub fn set_fork_handler(&self, handler: Option<ForkTxHandler>) {
        *self.fork_handler.write().unwrap_or_else(|e| e.into_inner()) = handler;
    }

    /// Return the most recent manifest [`BlobId`] committed by a guest-initiated snapshot.
    pub fn last_manifest_id(&self) -> Option<BlobId> {
        *self
            .last_manifest_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Dispatch any transactions that were already submitted to `guestfs` before this
    /// backend was installed (for example under the default `PendingTxBackend` between
    /// sandbox launch and `RunningSandbox::attach_snapshot_tx_backend`).
    ///
    /// Coordinates with [`GuestTxBackend::submit`] via `replay_dedup` so a transaction
    /// submitted concurrently with `GuestFs::set_tx_backend` is dispatched at most once.
    ///
    /// Strictly one-shot: subsequent calls on the same backend are no-ops.
    pub fn dispatch_pending(&self, guestfs: &GuestFs) {
        {
            let mut dedup = self.replay_dedup.lock().unwrap_or_else(|e| e.into_inner());
            if std::mem::replace(&mut dedup.replay_started, true) {
                return;
            }
        }
        let pending = guestfs.pending_transactions();
        for tx in pending {
            let claimed = {
                let mut dedup = self.replay_dedup.lock().unwrap_or_else(|e| e.into_inner());
                if dedup.claimed_by_submit.contains(&tx.tx_gen) {
                    false
                } else {
                    dedup.claimed_by_replay.insert(tx.tx_gen)
                }
            };
            if !claimed {
                continue;
            }
            let submission = TxSubmission {
                open_id: tx.open_id,
                tx_gen: tx.tx_gen,
                sandbox_epoch: tx.submitted_epoch,
                request: tx.request,
            };
            match self.dispatch_submission(submission) {
                Ok(TxOutcome::Pending) => {}
                Ok(TxOutcome::Ready(resp)) => {
                    let _ = guestfs.complete_transaction(tx.tx_gen, resp);
                }
                Err(errno) => {
                    let _ = guestfs.fail_transaction(tx.tx_gen, errno);
                }
            }
        }
        let mut dedup = self.replay_dedup.lock().unwrap_or_else(|e| e.into_inner());
        dedup.claimed_by_submit.clear();
        dedup.replay_done = true;
    }

    /// Signal the worker to stop accepting new transactions and close its channel.
    fn begin_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.take();
    }

    fn dispatch_submission(&self, submission: TxSubmission) -> Result<TxOutcome, Errno> {
        match &submission.request {
            TxRequest::Fork(_) => {
                let handler = self
                    .fork_handler
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(handler) = handler {
                    handler(submission)
                } else {
                    Ok(TxOutcome::Ready(
                        TxResponse::parent().with_extra("error", "fork requires control plane"),
                    ))
                }
            }
            TxRequest::Snapshot(req) => {
                let mode = parse_snapshot_mode(req)?;
                if self.shutdown.load(Ordering::Acquire) {
                    return Err(Errno::EIO);
                }
                let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
                let Some(sender) = guard.as_ref() else {
                    return Err(Errno::EIO);
                };
                match sender.try_send(SnapshotTxJob {
                    tx_gen: submission.tx_gen,
                    mode,
                }) {
                    Ok(()) => Ok(TxOutcome::Pending),
                    Err(mpsc::TrySendError::Full(_)) => Err(Errno::EAGAIN),
                    Err(mpsc::TrySendError::Disconnected(_)) => Err(Errno::EIO),
                }
            }
        }
    }
}

impl GuestTxBackend for WardenGuestTxBackend {
    fn submit(&self, submission: TxSubmission) -> Result<TxOutcome, Errno> {
        {
            let mut dedup = self.replay_dedup.lock().unwrap_or_else(|e| e.into_inner());
            if dedup.claimed_by_replay.remove(&submission.tx_gen) {
                return Ok(TxOutcome::Pending);
            }
            if !dedup.replay_done {
                dedup.claimed_by_submit.insert(submission.tx_gen);
            }
        }
        self.dispatch_submission(submission)
    }
}

/// Owned lifecycle handle for an attached [`WardenGuestTxBackend`].
///
/// Signals shutdown and joins the `warden-guestfs-tx` worker thread cleanly on drop.
pub struct WardenGuestTxHandle {
    guestfs: Weak<GuestFs>,
    backend: Arc<WardenGuestTxBackend>,
    worker: Option<JoinHandle<()>>,
}

impl WardenGuestTxHandle {
    /// Return the underlying [`WardenGuestTxBackend`].
    pub fn backend(&self) -> &Arc<WardenGuestTxBackend> {
        &self.backend
    }

    /// Signal the worker thread to exit without blocking (safe to call before joining
    /// the guest runner thread).
    ///
    /// Replaces the `GuestFs` transaction backend with a failing backend (`Err(Errno::ESRCH)`)
    /// so any subsequent guest writes fail cleanly instead of lingering `Pending` forever.
    pub fn signal_stop(&self) {
        if let Some(guestfs) = self.guestfs.upgrade() {
            guestfs.set_tx_backend(FnTxBackend::new(|_| Err(Errno::ESRCH)));
        }
        self.backend.begin_shutdown();
    }

    /// Signal shutdown and join the worker thread.
    pub fn stop_and_join(&mut self) {
        self.signal_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for WardenGuestTxHandle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn parse_snapshot_mode(req: &SnapshotTxRequest) -> Result<SnapshotMode, Errno> {
    match req.mode.as_deref() {
        None | Some("delta") => Ok(SnapshotMode::Delta),
        Some("full") => Ok(SnapshotMode::Full),
        Some(_) => Err(Errno::EINVAL),
    }
}

fn map_warden_error_to_errno(err: &WardenError) -> Errno {
    match err {
        WardenError::SandboxExited => Errno::ESRCH,
        WardenError::Snapshot(
            SnapshotError::InvalidArgument(_) | SnapshotError::InvalidParts(_),
        ) => Errno::EINVAL,
        _ => Errno::EIO,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tx_worker(
    rx: mpsc::Receiver<SnapshotTxJob>,
    guestfs: Weak<GuestFs>,
    snapshotter: LiveSnapshotter,
    store: Arc<dyn BlobStore>,
    arch: HostArch,
    job_id: JobId,
    shutdown: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    last_manifest_id: Arc<Mutex<Option<BlobId>>>,
) {
    while let Ok(first) = rx.recv() {
        // Coalesce all currently queued snapshot requests into one batch so concurrent
        // guest writes are served by a single durable `snapshot_live` call (and on
        // shutdown, every queued transaction is failed cleanly).
        let mut batch = vec![first];
        while let Ok(next) = rx.try_recv() {
            batch.push(next);
        }

        if shutdown.load(Ordering::Acquire) || exited.load(Ordering::Acquire) {
            if let Some(g) = guestfs.upgrade() {
                for job in batch {
                    g.fail_transaction(job.tx_gen, Errno::ESRCH);
                }
            }
            break;
        }

        let Some(g) = guestfs.upgrade() else {
            break;
        };

        // Filter out any transactions whose FD was already closed/cancelled before
        // we start a stop-the-world snapshot.
        let pending = g.pending_transactions();
        let live_batch: Vec<SnapshotTxJob> = batch
            .into_iter()
            .filter(|job| pending.iter().any(|p| p.tx_gen == job.tx_gen))
            .collect();
        if live_batch.is_empty() {
            continue;
        }

        // Upgrade the coalesced batch to `Full` if any live request asked for `Full`.
        let mode = if live_batch.iter().any(|job| job.mode == SnapshotMode::Full) {
            SnapshotMode::Full
        } else {
            SnapshotMode::Delta
        };
        let options = match mode {
            SnapshotMode::Full => CaptureOptions::durable_full(job_id, arch),
            SnapshotMode::Delta => CaptureOptions::durable_delta(job_id, arch),
        };

        let result = snapshotter.snapshot_live(&store, options);
        match result {
            Ok(committed) => {
                let hex = format_blob_id_hex(&committed.manifest_id);
                *last_manifest_id.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(committed.manifest_id);
                let resp = TxResponse::parent()
                    .with_snapshot_id(hex.clone())
                    .with_manifest_digest(hex)
                    .with_job_id(job_id);
                for job in live_batch {
                    g.complete_transaction(job.tx_gen, resp.clone());
                }
            }
            Err(err) => {
                let errno = map_warden_error_to_errno(&err);
                for job in live_batch {
                    g.fail_transaction(job.tx_gen, errno);
                }
            }
        }
    }
}

/// [`GuestSignalSink`] wired to a live sandbox's [`TaskTables`] and [`VcpuRegistry`].
///
/// Installed on [`GuestFs::set_signal_sink`] so live `maintenance` notices automatically
/// queue catchable signals registered via `/run/rvisor/signal` using
/// [`TaskTables::queue_group_signal`] and kick the target thread group's vCPUs.
///
/// The sink is installed before `record_resume()` / `on_clone_restore()` on restore;
/// persisting `/run/rvisor/signal` registrations across snapshot/restore so `resumed` and
/// `cloned` transitions auto-deliver them is tracked in issue #659.
///
/// **Locking contract:** Callers must invoke [`GuestSignalSink::raise_group_signal`]
/// with zero kernel locks held (`held_lock_count() == 0`).
pub struct WardenGuestSignalSink {
    pub(crate) delivery_lock: Arc<Mutex<()>>,
    tasks: Weak<TaskTables>,
    quiescence: Arc<QuiescenceDomain>,
    vcpus: Arc<VcpuRegistry>,
}

impl WardenGuestSignalSink {
    /// Construct a new [`WardenGuestSignalSink`] for a live sandbox.
    pub fn new(
        tasks: Weak<TaskTables>,
        quiescence: Arc<QuiescenceDomain>,
        vcpus: Arc<VcpuRegistry>,
    ) -> Arc<Self> {
        Arc::new(Self {
            delivery_lock: Arc::new(Mutex::new(())),
            tasks,
            quiescence,
            vcpus,
        })
    }
}

impl GuestSignalSink for WardenGuestSignalSink {
    fn raise_group_signal(&self, tg: Handle<ThreadGroup>, _event: EventKey, signo: i32) {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "WardenGuestSignalSink::raise_group_signal must be called with no kernel locks held"
        );
        if !tg.is_valid() {
            return;
        }
        let Some(tasks) = self.tasks.upgrade() else {
            return;
        };
        let _delivery = self.delivery_lock.lock().unwrap_or_else(|e| e.into_inner());
        let thread = self.quiescence.register();
        let info = SigInfo {
            signo,
            errno: 0,
            code: SI_KERNEL,
            _pad: 0,
            fields: [0u8; 112],
        };
        if tasks.queue_group_signal(tg, signo, info, &thread).is_ok() {
            self.vcpus.kick_thread_group(&tasks, tg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::BlobTag;

    #[test]
    fn blob_id_hex_round_trip() {
        let mut digest = [0u8; 32];
        for (i, b) in digest.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let id = BlobId::new(BlobTag(0x2a), digest);
        let hex = format_blob_id_hex(&id);
        assert_eq!(hex.len(), BlobId::WIRE_LEN * 2);
        assert_eq!(parse_blob_id_hex(&hex), Some(id));
        assert_eq!(parse_blob_id_hex("deadbeef"), None);
        // Leading '+' in any 2-byte chunk (accepted by u8::from_str_radix) must be rejected.
        let plus_prefix = format!("+0{}", &hex[2..]);
        assert_eq!(parse_blob_id_hex(&plus_prefix), None);
        let plus_mid = format!("{}+a{}", &hex[..4], &hex[6..]);
        assert_eq!(parse_blob_id_hex(&plus_mid), None);
    }
}
