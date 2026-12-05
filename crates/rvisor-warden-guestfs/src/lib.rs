#![forbid(unsafe_code)]

//! In-sandbox `/run/rvisor` guest interface pseudo-filesystem (Package S8).
//!
//! Built directly on `rvisor-kernel-fs`'s [`AttrTree`] / [`AttrOps`] / [`AttrNotifier`]
//! framework, exposing a wire-compatible interface for guest processes and `rvisor-guest`:
//!
//! - `events` (`0o444`): monotonic `cloned`, `resumed`, and `maintenance` counters with
//!   kernfs-style per-open `seen_generation` and `POLLPRI | POLLERR` edge delivery.
//! - `maintenance` (`0o444`): active `<id> <migrate|pause|terminate|renumber> <remaining_ms>`
//!   notices computed dynamically via `Host::monotonic_nanos()` (Rule H1).
//! - `hold` (`0o600`, root-only): open-file-description-scoped maintenance holds
//!   (`<kind> <max_ms>`, `ack <event_id>`) automatically released on close / process exit.
//! - `signal` (`0o666`): per-`ThreadGroup` catchable signal registration cleared on `execve`,
//!   rejecting uncatchable `SIGKILL`/`SIGSTOP` with `EINVAL`.
//! - `meta/{job_id,template,region,tier}` (`0o555` dir, `0o444` files): read-only sandbox
//!   metadata supporting atomic clone identity rewrites (`apply_clone_identity`).
//! - `snapshot` & `fork` (`0o600`, root-only): per-open single-shot transaction files
//!   (`EBUSY` on second write) with `(tx_gen, sandbox_epoch)` tracking and clone resolution.
//! - `lifetime` (`0o600`, root-only): read-write sandbox TTL attribute (`<secs>` or `max`).
//! - `ready` (`0o666`): sticky guest-driven readiness flag (`0\n` until `1` is written, then `1\n`).

pub mod context;
pub mod events;
pub mod fs_diff;
pub mod hold;
pub mod lifetime;
pub mod maintenance;
pub mod meta;
pub mod ready;
pub mod signal;
pub mod snapshot;
pub mod transaction;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Mount, ThreadGroup};
use rvisor_kernel_fs::{
    AttrFileStore, AttrNotifier, AttrTree, CreateInodeSpec, FileKind, FileOps, Filesystem,
    MountFlags, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::{JobId, JobTier};

pub use context::{
    CallingContext, CallingContextGuard, current_calling_context, enter_calling_context,
    with_calling_context, with_calling_thread_group, with_calling_uid,
};
pub use events::{EventCounters, EventKey};
pub use fs_diff::{
    DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_PATCH_BYTES, FsDiff, FsDiffEntry, FsDiffFileKind,
    FsDiffOptions, compute_extent_fs_diff,
};
pub use hold::ActiveHold;
pub use lifetime::Lifetime;
pub use maintenance::{ActiveMaintenance, MaintenanceKind};
pub use meta::{SandboxMeta, format_job_tier};
pub use ready::GuestReadySink;
pub use signal::{GuestSignalSink, parse_signal_spec};
pub use snapshot::{
    GUESTFS_SNAPSHOT_MAGIC, GUESTFS_SNAPSHOT_VERSION, GuestFsOpenFd, GuestFsSnapshotDecodeError,
    GuestFsSnapshotState, SavedHold, SavedSignalRegistration, SavedTxEntry, SavedTxStatus,
};
pub use transaction::{
    FnTxBackend, ForkTxRequest, GuestTxBackend, PendingTransaction, PendingTxBackend,
    SnapshotTxRequest, TxKind, TxOutcome, TxRequest, TxResponse, TxRole, TxSubmission,
};

/// Default in-sandbox mountpoint for the warden-served guest interface.
pub const DEFAULT_MOUNT_PATH: &[u8] = b"/run/rvisor";

/// Initial configuration for constructing a [`GuestFs`] instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestFsConfig {
    pub job_id: JobId,
    pub template: String,
    pub region: String,
    pub tier: JobTier,
    pub lifetime: Lifetime,
    pub sandbox_epoch: u64,
}

impl GuestFsConfig {
    /// Construct a configuration for a sandbox with default `Lifetime::Max` and epoch `0`.
    pub fn new(
        job_id: JobId,
        template: impl Into<String>,
        region: impl Into<String>,
        tier: JobTier,
    ) -> Self {
        Self {
            job_id,
            template: template.into(),
            region: region.into(),
            tier,
            lifetime: Lifetime::Max,
            sandbox_epoch: 0,
        }
    }

    pub fn with_lifetime(mut self, lifetime: Lifetime) -> Self {
        self.lifetime = lifetime;
        self
    }

    pub fn with_sandbox_epoch(mut self, sandbox_epoch: u64) -> Self {
        self.sandbox_epoch = sandbox_epoch;
        self
    }
}

/// Specification of a custom character-device node added under `/run/rvisor` via
/// [`GuestFs::add_custom_node`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CustomNodeSpec {
    /// Permission bits (`0o777` mask).
    pub mode: u32,
    /// Character device number (`makedev(major, minor)`).
    pub rdev: u64,
    /// [`FileOps`] dispatch slot; must be at or above [`FileKind::CUSTOM_BASE`].
    pub kind: FileKind,
}

/// Warden-side coordinator and synthetic filesystem backing `/run/rvisor`.
pub struct GuestFs {
    tree: AttrTree,
    events: Arc<events::EventsState>,
    maintenance: Arc<maintenance::MaintenanceState>,
    holds: Arc<hold::HoldState>,
    signals: Arc<signal::SignalRegistry>,
    meta: Arc<meta::MetaState>,
    tx: Arc<transaction::TxStateStore>,
    lifetime: Arc<lifetime::LifetimeState>,
    ready: Arc<ready::ReadyState>,
}

impl GuestFs {
    /// Build a new [`GuestFs`] using the default [`PendingTxBackend`] (transactions stay
    /// pending until resolved via [`Self::complete_transaction`] or
    /// [`Self::resolve_pending_fork_for_clone`]).
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        attr_store: Arc<AttrFileStore>,
        config: GuestFsConfig,
    ) -> Result<Arc<Self>, Errno> {
        Self::with_backend(
            quiescence,
            thread,
            attr_store,
            config,
            Arc::new(PendingTxBackend),
        )
    }

    /// Build a new [`GuestFs`] wired to a custom [`GuestTxBackend`].
    pub fn with_backend(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        attr_store: Arc<AttrFileStore>,
        config: GuestFsConfig,
        tx_backend: Arc<dyn GuestTxBackend>,
    ) -> Result<Arc<Self>, Errno> {
        let tree = AttrTree::new(quiescence, thread, "guestfs", attr_store)?;

        let events = events::EventsState::new();
        let maintenance = maintenance::MaintenanceState::new();
        let holds = hold::HoldState::new();
        let signals = signal::SignalRegistry::new();
        let meta = meta::MetaState::new(SandboxMeta {
            job_id: config.job_id,
            template: config.template,
            region: config.region,
            tier: config.tier,
        });
        let tx = transaction::TxStateStore::new(config.sandbox_epoch, tx_backend);
        let lifetime = lifetime::LifetimeState::new(config.lifetime);
        let ready = ready::ReadyState::new();

        tree.add_file(
            thread,
            b"/events",
            events::EventsAttr::new(Arc::clone(&events)),
        )?;
        tree.add_file(
            thread,
            b"/maintenance",
            maintenance::MaintenanceAttr::new(Arc::clone(&maintenance)),
        )?;
        tree.add_file(thread, b"/hold", hold::HoldAttr::new(Arc::clone(&holds)))?;
        tree.add_file(
            thread,
            b"/signal",
            signal::SignalAttr::new(Arc::clone(&signals)),
        )?;
        tree.add_file(
            thread,
            b"/meta/job_id",
            meta::MetaFieldAttr::new(Arc::clone(&meta), meta::MetaField::JobId),
        )?;
        tree.add_file(
            thread,
            b"/meta/template",
            meta::MetaFieldAttr::new(Arc::clone(&meta), meta::MetaField::Template),
        )?;
        tree.add_file(
            thread,
            b"/meta/region",
            meta::MetaFieldAttr::new(Arc::clone(&meta), meta::MetaField::Region),
        )?;
        tree.add_file(
            thread,
            b"/meta/tier",
            meta::MetaFieldAttr::new(Arc::clone(&meta), meta::MetaField::Tier),
        )?;
        tree.add_file(
            thread,
            b"/snapshot",
            transaction::TxAttr::new(Arc::clone(&tx), TxKind::Snapshot),
        )?;
        tree.add_file(
            thread,
            b"/fork",
            transaction::TxAttr::new(Arc::clone(&tx), TxKind::Fork),
        )?;
        tree.add_file(
            thread,
            b"/lifetime",
            lifetime::LifetimeAttr::new(Arc::clone(&lifetime)),
        )?;
        tree.add_file(thread, b"/ready", ready::ReadyAttr::new(Arc::clone(&ready)))?;

        Ok(Arc::new(Self {
            tree,
            events,
            maintenance,
            holds,
            signals,
            meta,
            tx,
            lifetime,
            ready,
        }))
    }

    /// Construct a [`GuestFs`] and mount it on `vfs` at `mountpoint_path` (e.g. `b"/run/rvisor"`).
    pub fn mount_on(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        config: GuestFsConfig,
    ) -> Result<(Arc<Self>, Handle<Mount>), Errno> {
        Self::mount_on_with_backend(
            vfs,
            thread,
            fs_ctx,
            mountpoint_path,
            config,
            Arc::new(PendingTxBackend),
        )
    }

    /// Construct a [`GuestFs`] with a custom [`GuestTxBackend`] and mount it on `vfs`.
    pub fn mount_on_with_backend(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        config: GuestFsConfig,
        tx_backend: Arc<dyn GuestTxBackend>,
    ) -> Result<(Arc<Self>, Handle<Mount>), Errno> {
        let guestfs = Self::with_backend(
            Arc::clone(vfs.quiescence()),
            thread,
            Arc::clone(vfs.attr_store()),
            config,
            tx_backend,
        )?;
        let mount = vfs.mount_at(
            thread,
            fs_ctx,
            mountpoint_path,
            guestfs.filesystem(),
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        )?;
        Ok((guestfs, mount))
    }

    /// Construct a [`GuestFs`] and mount it at [`DEFAULT_MOUNT_PATH`] (`/run/rvisor`).
    pub fn mount_default(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        config: GuestFsConfig,
    ) -> Result<(Arc<Self>, Handle<Mount>), Errno> {
        Self::mount_on(vfs, thread, fs_ctx, DEFAULT_MOUNT_PATH, config)
    }

    /// Return the underlying [`Filesystem`] handle for mounting into a [`Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        self.tree.filesystem()
    }

    /// Add a custom character-device node under `/run/rvisor/<name>` and register its
    /// [`FileOps`] on `vfs`.
    ///
    /// `spec.kind` must be at or above [`FileKind::CUSTOM_BASE`], and `name` must be a single
    /// non-empty path component without `/` (nor `.` or `..`). The directory entry is created
    /// before registering `ops` on `vfs`, so a collision (`EEXIST`) leaves `vfs` untouched.
    pub fn add_custom_node(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        name: &[u8],
        spec: CustomNodeSpec,
        ops: Arc<dyn FileOps>,
    ) -> Result<(), Errno> {
        if spec.kind.0 < FileKind::CUSTOM_BASE {
            return Err(Errno::EINVAL);
        }
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(Errno::EINVAL);
        }
        let fs = self.tree.filesystem();
        let inode_spec = CreateInodeSpec::char_dev(spec.mode & 0o777, spec.rdev, spec.kind, 0);
        fs.create_entry(thread, fs.root_dentry(), name, &inode_spec, false)?;
        vfs.register_file_ops(spec.kind, ops);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Events (`cloned`, `resumed`, `maintenance`)
    // -----------------------------------------------------------------------

    /// Record a clone restore event: increments `cloned`, wakes pollers (`POLLPRI | POLLERR`),
    /// and dispatches registered `"cloned"` signals.
    ///
    /// Must NOT be called for live moves or live warden upgrades.
    pub fn record_clone(&self) -> u64 {
        let count = self.events.bump(EventKey::Cloned);
        self.signals.dispatch(EventKey::Cloned);
        count
    }

    /// Record a durable-manifest resume event: increments `resumed`, wakes pollers
    /// (`POLLPRI | POLLERR`), and dispatches registered `"resumed"` signals.
    ///
    /// Must NOT be called for live moves or live warden upgrades.
    pub fn record_resume(&self) -> u64 {
        let count = self.events.bump(EventKey::Resumed);
        self.signals.dispatch(EventKey::Resumed);
        count
    }

    /// Snapshot the current event counter values and change generation.
    pub fn events_snapshot(&self) -> EventCounters {
        self.events.snapshot()
    }

    /// Access the [`AttrNotifier`] for `/run/rvisor/events`.
    #[inline]
    pub fn events_notifier(&self) -> &AttrNotifier {
        self.events.notifier()
    }

    /// Number of currently open file descriptions on `/run/rvisor/events` (diagnostics).
    pub fn active_events_open_count(&self) -> usize {
        self.events.active_open_count()
    }

    // -----------------------------------------------------------------------
    // Maintenance notices (`/run/rvisor/maintenance`)
    // -----------------------------------------------------------------------

    /// Publish or update a maintenance event with an absolute monotonic `deadline_ns`
    /// (`Host::monotonic_nanos()`), bumping `events.maintenance` and waking pollers.
    pub fn publish_maintenance(
        &self,
        id: impl Into<String>,
        kind: MaintenanceKind,
        deadline_ns: u64,
    ) -> Result<u64, Errno> {
        self.publish_maintenance_with_reason(id, kind, deadline_ns, None)
    }

    /// Publish or update a maintenance event with an absolute monotonic `deadline_ns`
    /// (`Host::monotonic_nanos()`) and an optional single-token `reason` (e.g.,
    /// `"quota_exhausted"`), bumping `events.maintenance`, waking `/run/rvisor/events`
    /// pollers, and dispatching any registered `/run/rvisor/signal` signal for
    /// [`EventKey::Maintenance`].
    pub fn publish_maintenance_with_reason(
        &self,
        id: impl Into<String>,
        kind: MaintenanceKind,
        deadline_ns: u64,
        reason: Option<String>,
    ) -> Result<u64, Errno> {
        self.maintenance
            .publish_with_reason(id, kind, deadline_ns, reason)?;
        let count = self.events.bump(EventKey::Maintenance);
        self.signals.dispatch(EventKey::Maintenance);
        Ok(count)
    }

    /// Remove a maintenance notice by ID. Returns `true` if the notice existed.
    pub fn clear_maintenance(&self, id: &str) -> bool {
        self.maintenance.clear(id)
    }

    /// Return all currently active (non-expired) maintenance notices in deterministic order.
    pub fn active_maintenance(&self) -> Vec<ActiveMaintenance> {
        self.maintenance.active_snapshot_with_now().1
    }

    // -----------------------------------------------------------------------
    // Open-file-scoped holds (`/run/rvisor/hold`)
    // -----------------------------------------------------------------------

    /// Return all currently live holds registered for `kind`.
    pub fn active_holds_for(&self, kind: MaintenanceKind) -> Vec<ActiveHold> {
        self.holds.active_holds_for(kind)
    }

    /// Total number of live hold registrations across all maintenance kinds.
    pub fn active_hold_count(&self) -> usize {
        self.holds.active_count()
    }

    /// Return `true` when every relevant active hold has acknowledged `event_id`.
    ///
    /// When `event_id` matches an active maintenance notice, only holds registered for that
    /// notice's [`MaintenanceKind`] are checked. Otherwise, all live holds are checked.
    pub fn all_holds_acked(&self, event_id: &str) -> bool {
        if let Some(kind) = self.maintenance.kind_for(event_id) {
            self.holds.all_acked_for_kind(kind, event_id)
        } else {
            self.holds.all_acked_any(event_id)
        }
    }

    /// Return `true` when every live hold for `kind` has acknowledged `event_id`.
    pub fn all_holds_acked_for(&self, kind: MaintenanceKind, event_id: &str) -> bool {
        self.holds.all_acked_for_kind(kind, event_id)
    }

    /// Return the largest requested `max_ms` among currently active holds for `kind`.
    pub fn max_hold_ms(&self, kind: MaintenanceKind) -> Option<u64> {
        self.holds.max_hold_ms(kind)
    }

    /// Compute the furthest monotonic deadline (`Host::monotonic_nanos()`) the warden should
    /// wait for unacknowledged holds of `kind`, or `None` if no unacknowledged holds exist.
    pub fn max_hold_deadline_ns(&self, kind: MaintenanceKind) -> Option<u64> {
        let active_ev = self.maintenance.urgent_for_kind(kind);
        self.holds.max_hold_deadline_ns(kind, active_ev.as_ref())
    }

    /// Access the [`AttrNotifier`] woken when holds are registered, updated, acknowledged,
    /// or released.
    #[inline]
    pub fn hold_notifier(&self) -> &AttrNotifier {
        self.holds.notifier()
    }

    // -----------------------------------------------------------------------
    // Event-signal registrations (`/run/rvisor/signal`)
    // -----------------------------------------------------------------------

    /// Register a catchable signal for `(tg, event)` (or unregister when `signo == 0`).
    /// Rejects `SIGKILL`, `SIGSTOP`, and out-of-range numbers with [`Errno::EINVAL`].
    pub fn register_event_signal(
        &self,
        tg: Handle<ThreadGroup>,
        event: EventKey,
        signo: i32,
    ) -> Result<(), Errno> {
        self.signals.register(tg, event, signo)
    }

    /// Unregister a single `(tg, event)` signal registration.
    pub fn unregister_event_signal(&self, tg: Handle<ThreadGroup>, event: EventKey) -> Option<i32> {
        self.signals.unregister(tg, event)
    }

    /// Clear all signal registrations belonging to `tg` (called on `execve` and group exit).
    pub fn clear_signals_for_thread_group(&self, tg: Handle<ThreadGroup>) {
        self.signals.clear_thread_group(tg);
    }

    /// Convenience alias for [`Self::clear_signals_for_thread_group`] invoked on `execve`.
    #[inline]
    pub fn on_execve(&self, tg: Handle<ThreadGroup>) {
        self.clear_signals_for_thread_group(tg);
    }

    /// Return all registered `(EventKey, signo)` pairs for `tg`.
    pub fn registered_signals_for(&self, tg: Handle<ThreadGroup>) -> Vec<(EventKey, i32)> {
        self.signals.registered_for_group(tg)
    }

    /// Return all `(ThreadGroup, signo)` targets subscribed to `event`.
    pub fn signals_to_raise_for(&self, event: EventKey) -> Vec<(Handle<ThreadGroup>, i32)> {
        self.signals.targets_for_event(event)
    }

    /// Install or clear a [`GuestSignalSink`] invoked automatically whenever an event fires.
    pub fn set_signal_sink(&self, sink: Option<Arc<dyn GuestSignalSink>>) {
        self.signals.set_sink(sink);
    }

    /// Synchronously queue all signals registered for `event` into `tasks` via
    /// [`TaskTables::queue_group_signal`].
    pub fn deliver_event_signals(
        &self,
        tasks: &TaskTables,
        thread: &RegisteredThread,
        event: EventKey,
    ) -> usize {
        self.signals.deliver_to_tasks(tasks, thread, event)
    }

    // -----------------------------------------------------------------------
    // Metadata & clone identity rewrite (`/run/rvisor/meta/*`)
    // -----------------------------------------------------------------------

    /// Snapshot the current sandbox metadata values.
    pub fn meta_snapshot(&self) -> SandboxMeta {
        self.meta.snapshot()
    }

    /// Atomically rewrite the sandbox identity in `/run/rvisor/meta/*` on clone restore.
    pub fn apply_clone_identity(
        &self,
        new_job_id: JobId,
        new_region: Option<String>,
        new_tier: Option<JobTier>,
    ) {
        self.meta
            .apply_clone_identity(new_job_id, new_region, new_tier);
    }

    /// Full clone-restore transition: atomically rewrites `meta/*`, resolves waiting
    /// transaction FDs from earlier epochs as `clone`, and bumps the `cloned` counter.
    pub fn on_clone_restore(
        &self,
        new_job_id: JobId,
        new_epoch: u64,
        new_region: Option<String>,
        new_tier: Option<JobTier>,
    ) -> (usize, u64) {
        self.apply_clone_identity(new_job_id, new_region, new_tier);
        let resolved = self.resolve_pending_fork_for_clone(new_job_id, new_epoch);
        let cloned_count = self.record_clone();
        (resolved, cloned_count)
    }

    // -----------------------------------------------------------------------
    // Transactions (`/run/rvisor/snapshot` and `/run/rvisor/fork`)
    // -----------------------------------------------------------------------

    /// Return the current sandbox epoch used to fence clone transaction resolution.
    #[inline]
    pub fn sandbox_epoch(&self) -> u64 {
        self.tx.sandbox_epoch()
    }

    /// Replace the [`GuestTxBackend`] handling future `/run/rvisor/{snapshot,fork}` writes.
    pub fn set_tx_backend(&self, backend: Arc<dyn GuestTxBackend>) {
        self.tx.set_backend(backend);
    }

    /// Resolve a pending transaction identified by `tx_gen` with `response`.
    pub fn complete_transaction(&self, tx_gen: u64, response: TxResponse) -> bool {
        self.tx.complete_transaction(tx_gen, response)
    }

    /// Fail a pending transaction identified by `tx_gen` so waiting readers receive `errno`.
    pub fn fail_transaction(&self, tx_gen: u64, errno: Errno) -> bool {
        self.tx.fail_transaction(tx_gen, errno)
    }

    /// Resolve all waiting open transaction FDs from epochs `< new_epoch` as `clone`
    /// carrying `new_job_id` and `new_epoch`.
    pub fn resolve_pending_fork_for_clone(&self, new_job_id: JobId, new_epoch: u64) -> usize {
        self.tx
            .resolve_pending_for_clone(new_job_id, new_epoch, None, None)
    }

    /// Resolve all waiting open transaction FDs from epochs `< new_epoch` as `clone`,
    /// optionally attaching `snapshot_id` and `manifest_digest`.
    pub fn resolve_pending_transactions_for_clone(
        &self,
        new_job_id: JobId,
        new_epoch: u64,
        snapshot_id: Option<String>,
        manifest_digest: Option<String>,
    ) -> usize {
        self.tx
            .resolve_pending_for_clone(new_job_id, new_epoch, snapshot_id, manifest_digest)
    }

    /// Resolve all waiting open transaction FDs as a durable-manifest resume (`role parent`,
    /// `outcome resumed`), optionally attaching `snapshot_id` and `manifest_digest`.
    pub fn resolve_pending_for_resume(
        &self,
        job_id: JobId,
        snapshot_id: Option<String>,
        manifest_digest: Option<String>,
    ) -> usize {
        self.tx
            .resolve_pending_for_resume(job_id, snapshot_id, manifest_digest)
    }

    // -----------------------------------------------------------------------
    // Snapshot / Restore state persistence (Issue #659)
    // -----------------------------------------------------------------------

    /// Export all serializable `/run/rvisor` state (event counters, lifetime,
    /// signal registrations, active holds, pending/completed transactions, and the
    /// caller-collected open `/run/rvisor/*` FDs).
    ///
    /// `resolve_tgid` maps each live `Handle<ThreadGroup>` to its guest `tgid`;
    /// signal registrations whose thread group no longer resolves are skipped.
    pub fn export_snapshot_state(
        &self,
        mut open_fds: Vec<GuestFsOpenFd>,
        resolve_tgid: impl Fn(Handle<ThreadGroup>) -> Option<u32>,
    ) -> GuestFsSnapshotState {
        open_fds.sort_by_key(|f| f.fd);

        let mut signals: Vec<SavedSignalRegistration> = self
            .signals
            .export_entries()
            .into_iter()
            .filter_map(|(tg, event, signo)| {
                resolve_tgid(tg).map(|tgid| SavedSignalRegistration { tgid, event, signo })
            })
            .collect();
        signals.sort_by_key(|s| (s.tgid, s.event, s.signo));

        let (next_tx_gen, transactions) = self.tx.export_snapshot();

        GuestFsSnapshotState {
            events: self.events.snapshot(),
            lifetime: self.lifetime.get(),
            next_tx_gen,
            signals,
            holds: self.holds.export_all(),
            open_fds,
            events_open_seen: self.events.export_open_seen(),
            transactions,
            ready: self.ready.is_ready(),
        }
    }

    /// Restore serialized `/run/rvisor` state into this fresh [`GuestFs`] instance.
    ///
    /// Call this AFTER re-opening the saved `/run/rvisor/*` FDs (passing the resulting
    /// `old_open_id -> new_open_id` mapping in `open_id_map`) and BEFORE firing
    /// [`Self::record_resume`] or [`Self::on_clone_restore`] so restored signal
    /// registrations are dispatched automatically on restore/clone.
    ///
    /// Returns the list of restored transaction `new_open_id`s whose `AttrFileStore`
    /// entries should be marked as already transacted (`mark_transaction_done`).
    pub fn restore_snapshot_state(
        &self,
        state: &GuestFsSnapshotState,
        open_id_map: &HashMap<u64, u64>,
        resolve_tg: impl Fn(u32) -> Option<Handle<ThreadGroup>>,
    ) -> Result<Vec<u64>, Errno> {
        state.validate().map_err(|_| Errno::EINVAL)?;
        for hold in &state.holds {
            if !open_id_map.contains_key(&hold.open_id) {
                return Err(Errno::EINVAL);
            }
        }
        for &(open_id, _) in &state.events_open_seen {
            if !open_id_map.contains_key(&open_id) {
                return Err(Errno::EINVAL);
            }
        }
        for tx in &state.transactions {
            if !open_id_map.contains_key(&tx.open_id) {
                return Err(Errno::EINVAL);
            }
        }

        self.events
            .restore_state(state.events, &state.events_open_seen, open_id_map);
        self.lifetime.set(state.lifetime);
        self.ready.restore(state.ready);

        let mut resolved_signals = Vec::with_capacity(state.signals.len());
        for sig in &state.signals {
            if let Some(tg) = resolve_tg(sig.tgid) {
                resolved_signals.push((tg, sig.event, sig.signo));
            }
        }
        self.signals.restore_entries(&resolved_signals)?;

        self.holds.restore_holds(&state.holds, open_id_map);

        let restored_tx_open_ids =
            self.tx
                .restore_entries(state.next_tx_gen, &state.transactions, open_id_map);
        Ok(restored_tx_open_ids)
    }

    /// Snapshot all currently pending transactions in ascending `tx_gen` order.
    pub fn pending_transactions(&self) -> Vec<PendingTransaction> {
        self.tx.pending_transactions()
    }

    /// Access the [`AttrNotifier`] woken whenever a pending transaction completes, fails,
    /// resolves for clone, or rolls back.
    #[inline]
    pub fn tx_notifier(&self) -> &AttrNotifier {
        self.tx.notifier()
    }

    /// Explicit blocking wait helper for non-`FileOps` host/test callers awaiting `open_id`'s
    /// transaction response (never called from `FileOps::read` or while holding an `OnlinePin`).
    pub fn wait_transaction_result(
        &self,
        open_id: u64,
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>, Errno> {
        self.tx.wait_result(open_id, timeout)
    }

    /// Number of currently tracked open transaction FDs (diagnostics).
    pub fn active_tx_entry_count(&self) -> usize {
        self.tx.active_entry_count()
    }

    // -----------------------------------------------------------------------
    // Lifetime (`/run/rvisor/lifetime`)
    // -----------------------------------------------------------------------

    /// Return the current sandbox lifetime attribute.
    pub fn lifetime(&self) -> Lifetime {
        self.lifetime.get()
    }

    /// Update the sandbox lifetime attribute directly from the warden.
    pub fn set_lifetime(&self, lifetime: Lifetime) {
        self.lifetime.set(lifetime);
    }

    // -----------------------------------------------------------------------
    // Guest readiness (`/run/rvisor/ready`)
    // -----------------------------------------------------------------------

    /// Return `true` if the guest has declared readiness via `/run/rvisor/ready`.
    #[inline]
    pub fn is_ready(&self) -> bool {
        self.ready.is_ready()
    }

    /// Install or clear the [`GuestReadySink`] notified when `/run/rvisor/ready`
    /// transitions from `0` to `1`. Returns `true` if readiness was already declared; a
    /// write racing the install can do both, so the caller must tolerate a second wake.
    pub fn set_ready_sink(&self, sink: Option<Arc<dyn GuestReadySink>>) -> bool {
        self.ready.set_sink(sink)
    }
}
