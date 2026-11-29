//! Per-open single-shot transaction files (`/run/rvisor/snapshot` and `/run/rvisor/fork`, `0o600`).
//!
//! Each open file description records `(tx_gen, sandbox_epoch)` and executes at most one
//! transaction (`EBUSY` on any concurrent or subsequent `write()` so an unwound write never
//! re-triggers after restore). Backend callbacks run strictly outside `AttrFileStore` and
//! `TxStateStore` locks so stop-the-world never deadlocks.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{AttrContext, AttrNotifier, AttrOps, AttrReadMode, OpenFlags, PollEvents};
use rvisor_protocol::JobId;

use crate::context::{require_root, validate_single_token};
use crate::meta::format_job_id;

/// Transaction file kind (`/run/rvisor/snapshot` vs `/run/rvisor/fork`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum TxKind {
    Snapshot,
    Fork,
}

impl TxKind {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Fork => "fork",
        }
    }
}

/// Role returned in a transaction response (`role parent` vs `role clone`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum TxRole {
    Parent,
    Clone,
}

impl TxRole {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::Clone => "clone",
        }
    }
}

/// Parsed snapshot request written to `/run/rvisor/snapshot`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotTxRequest {
    pub mode: Option<String>,
    pub options: BTreeMap<String, String>,
}

/// Parsed fork request written to `/run/rvisor/fork`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForkTxRequest {
    pub options: BTreeMap<String, String>,
}

/// Typed transaction request submitted via `/run/rvisor/{snapshot,fork}`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TxRequest {
    Snapshot(SnapshotTxRequest),
    Fork(ForkTxRequest),
}

impl TxRequest {
    #[inline]
    pub const fn kind(&self) -> TxKind {
        match self {
            Self::Snapshot(_) => TxKind::Snapshot,
            Self::Fork(_) => TxKind::Fork,
        }
    }
}

/// Metadata passed to [`GuestTxBackend::submit`] when a guest writes a transaction file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TxSubmission {
    pub open_id: u64,
    pub tx_gen: u64,
    pub sandbox_epoch: u64,
    pub request: TxRequest,
}

/// Structured transaction response formatted back to guest readers in `rvisor-guest` wire format.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TxResponse {
    pub role: TxRole,
    pub snapshot_id: Option<String>,
    pub manifest_digest: Option<String>,
    pub job_id: Option<JobId>,
    pub extra: BTreeMap<String, String>,
}

impl TxResponse {
    /// Construct a parent-role response.
    pub fn parent() -> Self {
        Self {
            role: TxRole::Parent,
            snapshot_id: None,
            manifest_digest: None,
            job_id: None,
            extra: BTreeMap::new(),
        }
    }

    /// Construct a clone-role response carrying the clone's new [`JobId`] and epoch.
    pub fn clone_with_job(job_id: JobId, epoch: u64) -> Self {
        let mut extra = BTreeMap::new();
        extra.insert("epoch".to_owned(), epoch.to_string());
        Self {
            role: TxRole::Clone,
            snapshot_id: None,
            manifest_digest: None,
            job_id: Some(job_id),
            extra,
        }
    }

    pub fn with_snapshot_id(mut self, id: impl Into<String>) -> Self {
        self.snapshot_id = Some(id.into());
        self
    }

    pub fn with_manifest_digest(mut self, digest: impl Into<String>) -> Self {
        self.manifest_digest = Some(digest.into());
        self
    }

    pub fn with_job_id(mut self, job_id: JobId) -> Self {
        self.job_id = Some(job_id);
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra.insert(key.into(), value.into());
        self
    }

    /// Encode this response as flat `<key> <value>\n` lines compatible with
    /// `rvisor_guest::TransactionResult::parse`.
    pub fn format_wire(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let _ = writeln!(out, "role {}", self.role.as_str());
        if let Some(id) = &self.snapshot_id {
            let _ = writeln!(out, "snapshot_id {id}");
        }
        if let Some(digest) = &self.manifest_digest {
            let _ = writeln!(out, "manifest_digest {digest}");
        }
        if let Some(job_id) = self.job_id {
            let _ = writeln!(out, "job_id {}", format_job_id(job_id));
        }
        for (k, v) in &self.extra {
            if matches!(
                k.as_str(),
                "role" | "snapshot_id" | "manifest_digest" | "job_id"
            ) {
                continue;
            }
            let _ = writeln!(out, "{k} {v}");
        }
        out
    }
}

/// Immediate or deferred outcome returned by [`GuestTxBackend::submit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TxOutcome {
    /// Transaction completed synchronously; `read()` immediately serves `response`.
    Ready(TxResponse),
    /// Transaction is pending (e.g. awaiting stop-the-world / snapshot commit / clone restore).
    /// `write()` returns immediately; `read()` blocks (or returns `EAGAIN` if `O_NONBLOCK`)
    /// until resolved via `complete_transaction`, `fail_transaction`, or
    /// `resolve_pending_fork_for_clone`.
    Pending,
}

/// Snapshot of an open pending transaction row (for warden inspection / snapshot persistence).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingTransaction {
    pub open_id: u64,
    pub kind: TxKind,
    pub tx_gen: u64,
    pub submitted_epoch: u64,
    pub request: TxRequest,
}

/// Pluggable warden callback handling `/run/rvisor/snapshot` and `/run/rvisor/fork` writes.
///
/// Invoked strictly outside `AttrFileStore` and `GuestFs` mutexes so stop-the-world
/// coordination cannot deadlock.
pub trait GuestTxBackend: Send + Sync {
    fn submit(&self, submission: TxSubmission) -> Result<TxOutcome, Errno>;
}

/// Default backend that records every valid request as [`TxOutcome::Pending`] until the
/// warden resolves it via `complete_transaction` or `resolve_pending_fork_for_clone`.
#[derive(Copy, Clone, Debug, Default)]
pub struct PendingTxBackend;

impl GuestTxBackend for PendingTxBackend {
    fn submit(&self, _submission: TxSubmission) -> Result<TxOutcome, Errno> {
        Ok(TxOutcome::Pending)
    }
}

/// Closure-backed [`GuestTxBackend`] convenience adapter.
pub struct FnTxBackend<F>(F);

impl<F> FnTxBackend<F>
where
    F: Fn(TxSubmission) -> Result<TxOutcome, Errno> + Send + Sync + 'static,
{
    pub fn new(f: F) -> Arc<Self> {
        Arc::new(Self(f))
    }
}

impl<F> GuestTxBackend for FnTxBackend<F>
where
    F: Fn(TxSubmission) -> Result<TxOutcome, Errno> + Send + Sync + 'static,
{
    fn submit(&self, submission: TxSubmission) -> Result<TxOutcome, Errno> {
        (self.0)(submission)
    }
}

enum TxStatus {
    Pending,
    Ready(Vec<u8>),
    Failed(Errno),
}

struct TxEntry {
    open_id: u64,
    kind: TxKind,
    tx_gen: u64,
    submitted_epoch: u64,
    request: TxRequest,
    status: TxStatus,
}

/// Shared transaction coordinator backing `/run/rvisor/snapshot` and `/run/rvisor/fork`.
pub(crate) struct TxStateStore {
    next_tx_gen: AtomicU64,
    sandbox_epoch: AtomicU64,
    backend: RwLock<Arc<dyn GuestTxBackend>>,
    entries: Mutex<HashMap<u64, TxEntry>>,
    cv: Condvar,
    notifier: AttrNotifier,
}

impl TxStateStore {
    pub(crate) fn new(initial_epoch: u64, backend: Arc<dyn GuestTxBackend>) -> Arc<Self> {
        Arc::new(Self {
            next_tx_gen: AtomicU64::new(1),
            sandbox_epoch: AtomicU64::new(initial_epoch),
            backend: RwLock::new(backend),
            entries: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
            notifier: AttrNotifier::new(PollEvents::EMPTY),
        })
    }

    #[inline]
    pub(crate) fn sandbox_epoch(&self) -> u64 {
        self.sandbox_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn set_backend(&self, backend: Arc<dyn GuestTxBackend>) {
        *self.backend.write().unwrap() = backend;
    }

    /// Complete a pending transaction matching `tx_gen` with `response`.
    /// Returns `true` if a pending transaction was resolved.
    pub(crate) fn complete_transaction(&self, tx_gen: u64, response: TxResponse) -> bool {
        let bytes = response.format_wire();
        let resolved = {
            let mut guard = self.entries.lock().unwrap();
            let mut found = false;
            for entry in guard.values_mut() {
                if entry.tx_gen == tx_gen && matches!(entry.status, TxStatus::Pending) {
                    entry.status = TxStatus::Ready(bytes.clone());
                    found = true;
                    break;
                }
            }
            found
        };
        if resolved {
            self.cv.notify_all();
            self.notifier.notify(PollEvents::IN);
        }
        resolved
    }

    /// Fail a pending transaction matching `tx_gen` so blocked readers receive `Err(errno)`.
    pub(crate) fn fail_transaction(&self, tx_gen: u64, errno: Errno) -> bool {
        let resolved = {
            let mut guard = self.entries.lock().unwrap();
            let mut found = false;
            for entry in guard.values_mut() {
                if entry.tx_gen == tx_gen && matches!(entry.status, TxStatus::Pending) {
                    entry.status = TxStatus::Failed(errno);
                    found = true;
                    break;
                }
            }
            found
        };
        if resolved {
            self.cv.notify_all();
            self.notifier.notify(PollEvents::IN | PollEvents::ERR);
        }
        resolved
    }

    /// Advance `sandbox_epoch` to at least `new_epoch` and resolve every pending transaction
    /// submitted in an earlier epoch (`submitted_epoch < new_epoch`) as [`TxRole::Clone`].
    ///
    /// Returns the number of pending open file descriptions resolved.
    pub(crate) fn resolve_pending_for_clone(
        &self,
        new_job_id: JobId,
        new_epoch: u64,
        snapshot_id: Option<String>,
        manifest_digest: Option<String>,
    ) -> usize {
        self.sandbox_epoch.fetch_max(new_epoch, Ordering::AcqRel);
        let mut resp = TxResponse::clone_with_job(new_job_id, new_epoch);
        if let Some(id) = snapshot_id {
            resp = resp.with_snapshot_id(id);
        }
        if let Some(digest) = manifest_digest {
            resp = resp.with_manifest_digest(digest);
        }
        let wire = resp.format_wire();

        let resolved = {
            let mut guard = self.entries.lock().unwrap();
            let mut count = 0usize;
            for entry in guard.values_mut() {
                if matches!(entry.status, TxStatus::Pending) && entry.submitted_epoch < new_epoch {
                    entry.status = TxStatus::Ready(wire.clone());
                    count += 1;
                }
            }
            count
        };
        if resolved > 0 {
            self.cv.notify_all();
            self.notifier.notify(PollEvents::IN);
        }
        resolved
    }

    /// Return all currently pending transactions in ascending `tx_gen` order.
    pub(crate) fn pending_transactions(&self) -> Vec<PendingTransaction> {
        let guard = self.entries.lock().unwrap();
        let mut list: Vec<PendingTransaction> = guard
            .values()
            .filter(|e| matches!(e.status, TxStatus::Pending))
            .map(|e| PendingTransaction {
                open_id: e.open_id,
                kind: e.kind,
                tx_gen: e.tx_gen,
                submitted_epoch: e.submitted_epoch,
                request: e.request.clone(),
            })
            .collect();
        list.sort_by_key(|t| t.tx_gen);
        list
    }

    pub(crate) fn active_entry_count(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    fn close_open(&self, open_id: u64) {
        let removed = self.entries.lock().unwrap().remove(&open_id).is_some();
        if removed {
            self.cv.notify_all();
        }
    }

    fn submit_open(&self, open_id: u64, kind: TxKind, request: TxRequest) -> Result<(), Errno> {
        let tx_gen = self.next_tx_gen.fetch_add(1, Ordering::AcqRel);
        let epoch = self.sandbox_epoch.load(Ordering::Acquire);

        {
            let mut guard = self.entries.lock().unwrap();
            guard.insert(
                open_id,
                TxEntry {
                    open_id,
                    kind,
                    tx_gen,
                    submitted_epoch: epoch,
                    request: request.clone(),
                    status: TxStatus::Pending,
                },
            );
        }

        // Invoke backend strictly OUTSIDE `self.entries` and `AttrFileStore` locks!
        let backend = self.backend.read().unwrap().clone();
        let outcome = backend.submit(TxSubmission {
            open_id,
            tx_gen,
            sandbox_epoch: epoch,
            request,
        });

        match outcome {
            Ok(TxOutcome::Pending) => Ok(()),
            Ok(TxOutcome::Ready(resp)) => {
                let wire = resp.format_wire();
                let updated = {
                    let mut guard = self.entries.lock().unwrap();
                    if let Some(entry) = guard.get_mut(&open_id)
                        && matches!(entry.status, TxStatus::Pending)
                    {
                        entry.status = TxStatus::Ready(wire);
                        true
                    } else {
                        false
                    }
                };
                if updated {
                    self.cv.notify_all();
                    self.notifier.notify(PollEvents::IN);
                }
                Ok(())
            }
            Err(e) => {
                self.entries.lock().unwrap().remove(&open_id);
                self.cv.notify_all();
                Err(e)
            }
        }
    }

    fn read_open(&self, open_id: u64, nonblock: bool) -> Result<Vec<u8>, Errno> {
        let mut guard = self.entries.lock().unwrap();
        loop {
            match guard.get(&open_id).map(|e| &e.status) {
                None => return Ok(Vec::new()),
                Some(TxStatus::Ready(bytes)) => return Ok(bytes.clone()),
                Some(TxStatus::Failed(errno)) => return Err(*errno),
                Some(TxStatus::Pending) => {
                    if nonblock {
                        return Err(Errno::EAGAIN);
                    }
                    guard = self.cv.wait(guard).unwrap();
                }
            }
        }
    }

    fn ready_len(&self, open_id: u64) -> u64 {
        let guard = self.entries.lock().unwrap();
        match guard.get(&open_id).map(|e| &e.status) {
            Some(TxStatus::Ready(bytes)) => bytes.len() as u64,
            _ => 0,
        }
    }

    fn poll_open(&self, open_id: u64) -> PollEvents {
        let guard = self.entries.lock().unwrap();
        match guard.get(&open_id).map(|e| &e.status) {
            None => PollEvents::OUT,
            Some(TxStatus::Pending) => PollEvents::EMPTY,
            Some(TxStatus::Ready(_)) => PollEvents::IN,
            Some(TxStatus::Failed(_)) => PollEvents::IN | PollEvents::ERR,
        }
    }

    #[inline]
    fn notifier(&self) -> &AttrNotifier {
        &self.notifier
    }
}

fn parse_tx_request(kind: TxKind, data: &[u8]) -> Result<TxRequest, Errno> {
    let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
    let mut seen_action = false;
    let mut mode: Option<String> = None;
    let mut options = BTreeMap::new();
    let mut line_count = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        line_count += 1;
        let mut parts = line.split_ascii_whitespace();
        let key = parts.next().ok_or(Errno::EINVAL)?;
        let val = parts.next().ok_or(Errno::EINVAL)?;
        if parts.next().is_some() {
            return Err(Errno::EINVAL);
        }
        validate_single_token(key)?;
        validate_single_token(val)?;
        if key.contains('=') {
            return Err(Errno::EINVAL);
        }

        match key {
            "action" => {
                if seen_action || val != kind.as_str() {
                    return Err(Errno::EINVAL);
                }
                seen_action = true;
            }
            "mode" if kind == TxKind::Snapshot => {
                if mode.is_some() {
                    return Err(Errno::EINVAL);
                }
                mode = Some(val.to_owned());
            }
            _ => {
                if options.insert(key.to_owned(), val.to_owned()).is_some() {
                    return Err(Errno::EINVAL);
                }
            }
        }
    }

    if line_count == 0 {
        return Err(Errno::EINVAL);
    }

    Ok(match kind {
        TxKind::Snapshot => TxRequest::Snapshot(SnapshotTxRequest { mode, options }),
        TxKind::Fork => TxRequest::Fork(ForkTxRequest { options }),
    })
}

/// `AttrOps` implementation for `/run/rvisor/snapshot` and `/run/rvisor/fork` (`0o600`).
pub(crate) struct TxAttr {
    store: Arc<TxStateStore>,
    kind: TxKind,
}

impl TxAttr {
    pub(crate) fn new(store: Arc<TxStateStore>, kind: TxKind) -> Arc<Self> {
        Arc::new(Self { store, kind })
    }
}

impl AttrOps for TxAttr {
    fn mode(&self) -> u32 {
        0o600
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::Transaction
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        require_root(ctx)
    }

    fn on_close(&self, ctx: &AttrContext) {
        self.store.close_open(ctx.open_id);
    }

    fn transact(&self, ctx: &AttrContext, data: &[u8]) -> Result<Vec<u8>, Errno> {
        require_root(ctx)?;
        let req = parse_tx_request(self.kind, data)?;
        self.store.submit_open(ctx.open_id, self.kind, req)?;
        Ok(Vec::new())
    }

    fn read_transaction(&self, ctx: &AttrContext) -> Result<Option<Vec<u8>>, Errno> {
        require_root(ctx)?;
        let nonblock = ctx.flags.contains(OpenFlags::NONBLOCK);
        let bytes = self.store.read_open(ctx.open_id, nonblock)?;
        Ok(Some(bytes))
    }

    fn transaction_len(&self, ctx: &AttrContext) -> Option<u64> {
        Some(self.store.ready_len(ctx.open_id))
    }

    fn poll_readiness(&self, ctx: &AttrContext) -> PollEvents {
        self.store.poll_open(ctx.open_id)
    }

    fn notifier(&self) -> Option<&AttrNotifier> {
        Some(self.store.notifier())
    }
}
