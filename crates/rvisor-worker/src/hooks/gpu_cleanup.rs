//! GPU slot scrub & `rvisor-warden-gpuio` broker cleanup hook.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rvisor_protocol::JobId;
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::{CleanMarkStoreError, GpuHealthChecker, GpuScrubber, GpuSlotKey};

use super::gpu_scrub_adapter::{PersistedGpuScrubAdapter, unfinished_cleanup};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GpuCleanupReason {
    SandboxExited,
    SandboxKilled,
    StartupFailed,
    WorkerDrain,
    SelfFenced,
}

/// Lifecycle state tracked for one GPU device minor by [`DefaultGpuCleanupAdapter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GpuSlotState {
    Dirty { reason: GpuCleanupReason },
    Scrubbing,
    Clean,
    Assigned(JobId),
    Faulted(String),
}

/// Summary of cleanup actions taken for a single sandbox.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuCleanupReport {
    pub job_id: JobId,
    pub slots_marked_dirty: usize,
    pub brokers_detached: usize,
}

/// Adapter trait decoupling `rvisor-worker` lifecycle events from concrete GPU
/// scrub managers and `rvisor-warden-gpuio` broker teardown.
pub trait GpuScrubAdapter: fmt::Debug + Send + Sync {
    /// Return recovered jobs for the hook to guard, or install the barrier in the adapter itself.
    fn recover(&self, recovery: io::Result<HashSet<JobId>>) -> io::Result<HashSet<JobId>> {
        recovery
    }

    /// Record assignment of GPU device minors to `job_id`.
    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String>;

    fn clean_slot_count(&self, _eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
        0
    }

    /// Atomically acquire `count` `Clean` GPU slots for `job_id`, transitioning them
    /// to `Assigned` (and durably invalidating persisted clean marks before leasing).
    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        let _ = (job_id, count, eligible);
        Err("GPU slot acquisition is not supported by this adapter".into())
    }

    /// Restore active GPU slot leases for a live job handed over during worker
    /// live self-upgrade, preventing the slots from being scrubbed or re-assigned
    /// while the handed-over sandbox is still running.
    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        let _ = (job_id, slots);
        Err("GPU slot lease adoption is not supported by this adapter".into())
    }

    /// Register an optional `rvisor-warden-gpuio` broker Unix socket for `job_id`.
    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf);

    /// Mark assigned GPU slots dirty and clean up broker state on sandbox exit/failure/fence.
    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport;

    /// Notify adapter that the worker entered drain/cordon; returns count of dirty slots.
    fn on_worker_drain(&self) -> usize;
}

struct DefaultGpuCleanupState {
    slots: BTreeMap<u32, GpuSlotState>,
    job_brokers: HashMap<JobId, PathBuf>,
    cleanups_completed: u64,
    drains_notified: u64,
}

/// Default in-process GPU scrub & `rvisor-warden-gpuio` broker cleanup adapter.
///
/// Tracks per-minor GPU slot state (`Dirty -> Scrubbing -> Clean -> Assigned ->
/// Dirty`) so freed GPUs are never reassigned before scrubbing, and records
/// `rvisor-warden-gpuio` broker socket detach/cleanup on sandbox exit or drain.
pub struct DefaultGpuCleanupAdapter {
    inner: Mutex<DefaultGpuCleanupState>,
}

impl fmt::Debug for DefaultGpuCleanupAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("DefaultGpuCleanupAdapter")
            .field("slots", &guard.slots)
            .field("tracked_brokers", &guard.job_brokers.len())
            .field("cleanups_completed", &guard.cleanups_completed)
            .field("drains_notified", &guard.drains_notified)
            .finish()
    }
}

impl Default for DefaultGpuCleanupAdapter {
    fn default() -> Self {
        Self::new(0)
    }
}

impl DefaultGpuCleanupAdapter {
    /// Initialize an adapter managing `gpu_count` host GPU minors (`0..gpu_count`).
    ///
    /// Newly discovered slots start in [`GpuSlotState::Clean`] when explicitly
    /// marked or [`GpuSlotState::Dirty`] until scrubbed; use
    /// [`Self::with_dirty_inventory`] to require boot-time scrubbing before
    /// first assignment.
    pub fn new(gpu_count: u16) -> Self {
        let mut slots = BTreeMap::new();
        for minor in 0..u32::from(gpu_count) {
            slots.insert(minor, GpuSlotState::Clean);
        }
        Self {
            inner: Mutex::new(DefaultGpuCleanupState {
                slots,
                job_brokers: HashMap::new(),
                cleanups_completed: 0,
                drains_notified: 0,
            }),
        }
    }

    /// Initialize an adapter where every slot starts [`GpuSlotState::Dirty`]
    /// until explicitly scrubbed.
    pub fn with_dirty_inventory(gpu_count: u16) -> Self {
        let mut slots = BTreeMap::new();
        for minor in 0..u32::from(gpu_count) {
            slots.insert(
                minor,
                GpuSlotState::Dirty {
                    reason: GpuCleanupReason::WorkerDrain,
                },
            );
        }
        Self {
            inner: Mutex::new(DefaultGpuCleanupState {
                slots,
                job_brokers: HashMap::new(),
                cleanups_completed: 0,
                drains_notified: 0,
            }),
        }
    }

    /// Inspect current state of GPU minor `minor`.
    pub fn slot_state(&self, minor: u32) -> Option<GpuSlotState> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .get(&minor)
            .cloned()
    }

    /// List all device minors currently requiring scrub before reassignment.
    pub fn dirty_slots(&self) -> Vec<u32> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .iter()
            .filter_map(|(&minor, st)| matches!(st, GpuSlotState::Dirty { .. }).then_some(minor))
            .collect()
    }

    /// Transition a `Dirty` slot through `Scrubbing` to `Clean`.
    pub fn complete_scrub(&self, minor: u32) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = guard.slots.get_mut(&minor) else {
            return Err(format!("unknown GPU minor {minor}"));
        };
        match slot {
            GpuSlotState::Dirty { .. } | GpuSlotState::Scrubbing => {
                *slot = GpuSlotState::Clean;
                Ok(())
            }
            other => Err(format!("cannot scrub GPU minor {minor} in state {other:?}")),
        }
    }

    /// Number of sandbox cleanup callbacks executed.
    pub fn cleanups_completed(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cleanups_completed
    }

    /// Number of worker drain notifications received.
    pub fn drains_notified(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drains_notified
    }
}

pub(super) fn minor_slot(minor: u32) -> GpuSlotKey {
    let mut bytes = [0; 16];
    bytes[12..].copy_from_slice(&minor.to_be_bytes());
    GpuSlotKey::whole_gpu(minor, GpuUuid::from_bytes(bytes))
}

impl GpuScrubAdapter for DefaultGpuCleanupAdapter {
    fn clean_slot_count(&self, eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .iter()
            .filter(|(minor, state)| {
                matches!(state, GpuSlotState::Clean) && eligible(&minor_slot(**minor))
            })
            .count()
    }

    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &minor in device_minors {
            match guard.slots.get(&minor) {
                Some(GpuSlotState::Clean) => {}
                Some(other) => {
                    return Err(format!(
                        "GPU minor {minor} cannot be assigned to {job_id} in state {other:?}"
                    ));
                }
                None => return Err(format!("unknown GPU minor {minor}")),
            }
        }
        for &minor in device_minors {
            guard.slots.insert(minor, GpuSlotState::Assigned(job_id));
        }
        Ok(())
    }

    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        let needed = usize::from(count);
        if needed == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let minors: Vec<u32> = guard
            .slots
            .iter()
            .filter_map(|(&minor, state)| {
                (matches!(state, GpuSlotState::Clean) && eligible(&minor_slot(minor)))
                    .then_some(minor)
            })
            .take(needed)
            .collect();
        if minors.len() < needed {
            return Err(format!(
                "only {} clean GPU slot(s) available, need {needed}",
                minors.len()
            ));
        }
        let mut slots = Vec::with_capacity(needed);
        for minor in minors {
            guard.slots.insert(minor, GpuSlotState::Assigned(job_id));
            slots.push(minor_slot(minor));
        }
        Ok(slots)
    }

    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.job_brokers.insert(job_id, broker_socket);
    }

    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for slot in slots {
            match guard.slots.get(&slot.host_minor) {
                Some(GpuSlotState::Assigned(owner)) if *owner != job_id => {
                    return Err(format!(
                        "GPU minor {} is already assigned to {owner}, cannot adopt for {job_id}",
                        slot.host_minor
                    ));
                }
                Some(GpuSlotState::Faulted(reason)) => {
                    return Err(format!(
                        "GPU minor {} is faulted ({reason}), cannot adopt for {job_id}",
                        slot.host_minor
                    ));
                }
                Some(_) => {}
                None => return Err(format!("unknown GPU minor {}", slot.host_minor)),
            }
        }
        for slot in slots {
            guard
                .slots
                .insert(slot.host_minor, GpuSlotState::Assigned(job_id));
        }
        Ok(())
    }

    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        let (slots_marked_dirty, broker_path) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut dirty = 0usize;
            for state in guard.slots.values_mut() {
                if matches!(state, GpuSlotState::Assigned(assigned) if *assigned == job_id) {
                    *state = GpuSlotState::Dirty { reason };
                    dirty += 1;
                }
            }
            let broker = guard.job_brokers.remove(&job_id);
            guard.cleanups_completed = guard.cleanups_completed.saturating_add(1);
            (dirty, broker)
        };

        let mut brokers_detached = 0usize;
        if let Some(socket_path) = broker_path {
            // Probe broker socket asynchronously off the critical exit/fence path so a
            // wedged `rvisor-warden-gpuio` Unix socket can never block self-fencing or
            // sandbox cleanup; the broker automatically tears down host descriptors once
            // the last attached warden disconnects.
            #[cfg(target_os = "linux")]
            if socket_path.exists() {
                let path = socket_path;
                let _ = std::thread::Builder::new()
                    .name("gpuio-detach".into())
                    .spawn(move || {
                        if let Ok(client) = rvisor_warden_gpuio::BrokerClient::connect(&path) {
                            let _ = client.ping(1);
                        }
                    });
            }
            #[cfg(not(target_os = "linux"))]
            let _ = &socket_path;
            brokers_detached = 1;
        }

        GpuCleanupReport {
            job_id,
            slots_marked_dirty,
            brokers_detached,
        }
    }

    fn on_worker_drain(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.drains_notified = guard.drains_notified.saturating_add(1);
        guard
            .slots
            .values()
            .filter(|st| matches!(st, GpuSlotState::Dirty { .. }))
            .count()
    }
}

/// Teardown seam invoked by [`GpuCleanupHook`] to stop and clean up a sandbox's
/// confined `rvisor-warden-gpuio` broker and its device cgroup.
pub trait GpuBrokerCleaner: fmt::Debug + Send + Sync {
    /// Tear down any broker and device cgroup associated with `job_id`.
    ///
    /// Returns `Ok(true)` if a broker was cleaned up, `Ok(false)` if none was tracked.
    fn cleanup_job_broker(&self, job_id: JobId) -> Result<bool, String>;
}

/// [`GpuBrokerCleaner`] for confined `gpuio` broker + device cgroup teardown.
#[derive(Clone, Debug)]
pub struct GpuCleanupHook {
    models: Arc<HashMap<GpuUuid, String>>,
    pub(super) adapter: Arc<dyn GpuScrubAdapter>,
    broker_cleaner: Option<Arc<dyn GpuBrokerCleaner>>,
    broker_teardown: Arc<Mutex<()>>,
    failed_cleanups: Arc<Mutex<HashSet<JobId>>>,
    pending_cleanups: Arc<Mutex<HashMap<JobId, usize>>>,
    injected_recovered: Option<Arc<Mutex<HashSet<JobId>>>>,
}

/// A job's GPU cleanup under way: while one lives, no attempt of the job is admitted or leased.
pub(crate) struct PendingGpuCleanup {
    pending: Arc<Mutex<HashMap<JobId, usize>>>,
    job_id: JobId,
}

impl Drop for PendingGpuCleanup {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = pending.get_mut(&self.job_id) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.job_id);
            }
        }
    }
}

impl GpuCleanupHook {
    pub fn new(adapter: Arc<dyn GpuScrubAdapter>) -> Self {
        Self {
            adapter,
            models: Arc::default(),
            broker_teardown: Arc::default(),
            failed_cleanups: Arc::default(),
            pending_cleanups: Arc::default(),
            injected_recovered: None,
            broker_cleaner: None,
        }
    }

    pub(crate) fn recover_injected(&mut self, recovery: io::Result<HashSet<JobId>>) {
        match self.adapter.recover(recovery) {
            Ok(jobs) if !jobs.is_empty() => {
                self.injected_recovered = Some(Arc::new(Mutex::new(jobs)))
            }
            Ok(_) => {}
            Err(err) => {
                let _ = writeln!(io::stderr(), "rvisor-worker: GPU scrubbing held: {err}");
                self.adapter = Arc::new(DefaultGpuCleanupAdapter::new(0));
            }
        }
    }

    fn check_injected_recovery(&self) -> Result<(), String> {
        if self
            .injected_recovered
            .as_ref()
            .is_some_and(|jobs| !jobs.lock().unwrap_or_else(|e| e.into_inner()).is_empty())
        {
            return Err("waiting for recovered GPU jobs".into());
        }
        Ok(())
    }

    pub fn default_for_gpu_count(gpu_count: u16) -> Self {
        Self::new(Arc::new(DefaultGpuCleanupAdapter::new(gpu_count)))
    }

    /// Construct a production hook backed by [`PersistedGpuScrubAdapter`] (`FileCleanMarkStore`)
    /// and an optional [`GpuBrokerCleaner`] (e.g. [`crate::gpu_broker::GpuBrokerManager`]).
    pub fn persisted(
        slots: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        mark_dir: impl Into<PathBuf>,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
        broker_cleaner: Option<Arc<dyn GpuBrokerCleaner>>,
    ) -> Result<(Self, Arc<PersistedGpuScrubAdapter>), CleanMarkStoreError> {
        let adapter = Arc::new(PersistedGpuScrubAdapter::open(
            slots,
            boot_id,
            mark_dir,
            scrubber,
            health_checker,
        )?);
        let hook = Self {
            adapter: Arc::clone(&adapter) as Arc<dyn GpuScrubAdapter>,
            models: Arc::default(),
            broker_teardown: Arc::default(),
            failed_cleanups: Arc::default(),
            pending_cleanups: Arc::default(),
            injected_recovered: None,
            broker_cleaner,
        };
        Ok((hook, adapter))
    }

    /// Construct a production hook wrapping an already-opened [`PersistedGpuScrubAdapter`]
    /// and an optional [`GpuBrokerCleaner`] (e.g. [`crate::gpu_broker::GpuBrokerManager`]).
    pub fn with_persisted_adapter(
        adapter: Arc<PersistedGpuScrubAdapter>,
        broker_cleaner: Option<Arc<dyn GpuBrokerCleaner>>,
    ) -> Self {
        Self {
            adapter: adapter as Arc<dyn GpuScrubAdapter>,
            models: Arc::default(),
            broker_teardown: Arc::default(),
            failed_cleanups: Arc::default(),
            pending_cleanups: Arc::default(),
            injected_recovered: None,
            broker_cleaner,
        }
    }

    /// Attach a [`GpuBrokerCleaner`] invoked during [`Self::on_job_cleanup`].
    pub fn with_broker_cleaner(mut self, cleaner: Arc<dyn GpuBrokerCleaner>) -> Self {
        self.broker_cleaner = Some(cleaner);
        self
    }

    fn check_acquisition(&self, job: JobId) -> Result<(), String> {
        if self.cleanup_pending(job)
            || self
                .failed_cleanups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&job)
        {
            return Err(unfinished_cleanup(job));
        }
        self.check_injected_recovery()
    }

    /// Taken under the lock that removes the job's entry from the worker's state and held
    /// through [`Self::on_job_cleanup`], so a cleanup never runs beside a later attempt.
    pub(crate) fn begin_cleanup(&self, job_id: JobId) -> PendingGpuCleanup {
        *self
            .pending_cleanups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(job_id)
            .or_default() += 1;
        PendingGpuCleanup {
            pending: Arc::clone(&self.pending_cleanups),
            job_id,
        }
    }

    pub(crate) fn cleanup_pending(&self, job_id: JobId) -> bool {
        self.pending_cleanups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&job_id)
    }

    pub fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        self.check_acquisition(job_id)?;
        self.adapter.on_job_assign(job_id, device_minors)
    }

    pub(crate) fn set_models(&mut self, models: HashMap<GpuUuid, String>) {
        self.models = Arc::new(models);
    }

    fn eligible(&self, kind: rvisor_protocol::GpuKind, slot: &GpuSlotKey) -> bool {
        kind == rvisor_protocol::GpuKind::ANY
            || self
                .models
                .get(&slot.uuid)
                .is_some_and(|model| kind.matches(model))
    }

    pub(crate) fn clean_slot_count(&self, kind: rvisor_protocol::GpuKind) -> usize {
        self.check_injected_recovery().map_or(0, |()| {
            self.adapter
                .clean_slot_count(&|slot| self.eligible(kind, slot))
        })
    }

    pub fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        kind: rvisor_protocol::GpuKind,
    ) -> Result<Vec<GpuSlotKey>, String> {
        self.check_acquisition(job_id)?;
        self.adapter
            .acquire_clean_slots(job_id, count, &|slot| self.eligible(kind, slot))
    }

    pub fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        self.check_acquisition(job_id)?;
        self.adapter.adopt_leased_slots(job_id, slots)
    }

    pub fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        self.adapter.register_gpuio_broker(job_id, broker_socket);
    }

    pub fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        // Strict safety invariant: stop/reap the confined gpuio broker and remove its
        // device cgroup BEFORE releasing the GPU slot(s) to Dirty / scrubbing so no live
        // broker process still holds open device file descriptors during scrub.
        let mut broker_cleaned = false;
        if let Some(ref cleaner) = self.broker_cleaner {
            let _teardown = self
                .broker_teardown
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let result = cleaner.cleanup_job_broker(job_id);
            let mut failed = self
                .failed_cleanups
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(true) => {
                    failed.remove(&job_id);
                    broker_cleaned = true;
                }
                Ok(false) if !failed.contains(&job_id) => {}
                result => {
                    if let Err(err) = result {
                        failed.insert(job_id);
                        let _ = writeln!(
                            io::stderr(),
                            "rvisor-worker: confined gpuio broker cleanup failed for {job_id}: {err}"
                        );
                    }
                    return GpuCleanupReport {
                        job_id,
                        slots_marked_dirty: 0,
                        brokers_detached: 0,
                    };
                }
            }
        }
        let mut report = self.adapter.on_job_cleanup(job_id, reason);
        if let Some(jobs) = &self.injected_recovered {
            jobs.lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&job_id);
        }
        if broker_cleaned && report.brokers_detached == 0 {
            report.brokers_detached = 1;
        }
        report
    }

    pub fn on_worker_drain(&self) -> usize {
        self.adapter.on_worker_drain()
    }
}
