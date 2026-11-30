//! `/run/rvisor` guest transaction & signal bridge for `rvisor-warden` (Step 8 / S8).
//!
//! Connects [`rvisor_warden_guestfs::GuestFs`] to [`crate::runtime::LiveSnapshotter`] and
//! [`rvisor_kernel_task::TaskTables`]:
//! - [`WardenGuestTxBackend`] handles guest writes to `/run/rvisor/snapshot` and
//!   `/run/rvisor/fork` without ever invoking stop-the-world on the calling guest vCPU thread
//!   (avoiding STW self-deadlock). Snapshot requests are dispatched over a bounded channel to
//!   a dedicated non-registered worker thread (`warden-guestfs-tx`), which runs
//!   [`LiveSnapshotter::snapshot_live`] and resolves the pending transaction with the
//!   committed manifest `BlobId` (or structured error).
//! - [`WardenGuestSignalSink`] implements [`GuestSignalSink`] so `/run/rvisor/events`
//!   transitions (`cloned`, `resumed`, `maintenance`) automatically queue catchable signals
//!   via [`TaskTables::queue_group_signal`] and kick the target thread group's vCPUs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak, mpsc};
use std::thread::{self, JoinHandle};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SigInfo};
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_sys::VcpuRegistry;
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_guestfs::{
    EventKey, GuestFs, GuestSignalSink, GuestTxBackend, PendingTxBackend, SnapshotTxRequest,
    TxOutcome, TxRequest, TxResponse, TxSubmission,
};
use rvisor_warden_snapshot::{CaptureOptions, SnapshotError, SnapshotMode};

use crate::error::WardenError;
use crate::runtime::LiveSnapshotter;

/// Bounded capacity for pending guest-initiated snapshot requests.
const TX_QUEUE_CAPACITY: usize = 16;

/// Optional callback invoked when a guest writes to `/run/rvisor/fork`.
pub type ForkTxHandler = Arc<dyn Fn(TxSubmission) -> Result<TxOutcome, Errno> + Send + Sync>;

/// Encode a 33-byte [`BlobId`] (`[tag, digest[0..32]]`) as 66 lowercase hex characters.
pub fn format_blob_id_hex(id: &BlobId) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = id.to_bytes();
    let mut out = String::with_capacity(BlobId::WIRE_LEN * 2);
    for &b in &bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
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

/// Non-blocking [`GuestTxBackend`] bridging `/run/rvisor/snapshot` and `/run/rvisor/fork`
/// onto a dedicated worker thread outside guest vCPU quiescence registration.
pub struct WardenGuestTxBackend {
    tx: Mutex<Option<mpsc::SyncSender<SnapshotTxJob>>>,
    shutdown: Arc<AtomicBool>,
    fork_handler: RwLock<Option<ForkTxHandler>>,
    last_manifest_id: Arc<Mutex<Option<BlobId>>>,
}

impl WardenGuestTxBackend {
    /// Construct a [`WardenGuestTxBackend`] and spawn its dedicated non-registered
    /// snapshot worker thread (`warden-guestfs-tx`).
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

    /// Signal the worker to stop accepting new transactions and close its channel.
    fn begin_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.take();
    }
}

impl GuestTxBackend for WardenGuestTxBackend {
    fn submit(&self, submission: TxSubmission) -> Result<TxOutcome, Errno> {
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
    pub fn signal_stop(&self) {
        if let Some(guestfs) = self.guestfs.upgrade() {
            guestfs.set_tx_backend(Arc::new(PendingTxBackend));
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
    while let Ok(job) = rx.recv() {
        if shutdown.load(Ordering::Acquire) || exited.load(Ordering::Acquire) {
            if let Some(g) = guestfs.upgrade() {
                g.fail_transaction(job.tx_gen, Errno::ESRCH);
            }
            break;
        }

        let options = match job.mode {
            SnapshotMode::Full => CaptureOptions::durable_full(job_id, arch),
            SnapshotMode::Delta => CaptureOptions::durable_delta(job_id, arch),
        };

        let result = snapshotter.snapshot_live(&store, options);
        let Some(g) = guestfs.upgrade() else {
            break;
        };
        match result {
            Ok(committed) => {
                let hex = format_blob_id_hex(&committed.manifest_id);
                *last_manifest_id.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(committed.manifest_id);
                let resp = TxResponse::parent()
                    .with_snapshot_id(hex.clone())
                    .with_manifest_digest(hex)
                    .with_job_id(job_id);
                g.complete_transaction(job.tx_gen, resp);
            }
            Err(err) => {
                g.fail_transaction(job.tx_gen, map_warden_error_to_errno(&err));
            }
        }
    }
}

/// [`GuestSignalSink`] wired to a live sandbox's [`TaskTables`] and [`VcpuRegistry`].
///
/// Installed on [`GuestFs::set_signal_sink`] so every `/run/rvisor/events` transition
/// (`cloned`, `resumed`, `maintenance`) automatically queues catchable signals via
/// [`TaskTables::queue_group_signal`] and kicks the target thread group's vCPUs.
pub struct WardenGuestSignalSink {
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
            tasks,
            quiescence,
            vcpus,
        })
    }
}

impl GuestSignalSink for WardenGuestSignalSink {
    fn raise_group_signal(&self, tg: Handle<ThreadGroup>, _event: EventKey, signo: i32) {
        if !tg.is_valid() {
            return;
        }
        let Some(tasks) = self.tasks.upgrade() else {
            return;
        };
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
    }
}
