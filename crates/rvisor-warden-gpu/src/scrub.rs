//! GPU & MIG-slice scrub and health-check lifecycle state machine.
//!
//! Ensures freed GPUs and MIG slices cannot leak residual tenant memory or pass
//! a faulted card to the next tenant:
//!
//! - Starts [`GpuLeaseState::Dirty`] by default unless a persisted clean mark
//!   verified for the current host boot proves the card/slice was scrubbed and
//!   never assigned since.
//! - State transitions:
//!   `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty`
//!   (on exit, kill, or crash).
//! - Persisted clean marks are removed **before** transitioning to `Assigned`,
//!   so a worker restart or crash mid-workload always re-discovers the GPU as
//!   `Dirty`.
//! - Refuses assignment for `Dirty`, `Scrubbing`, `HealthChecking`, `Assigned`,
//!   and `Faulted` slots.
//! - A failed health-check (or fatal scrub hardware fault) transitions the slot
//!   to [`GpuLeaseState::Faulted`] (quarantined) until explicit operator recovery.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::JobId;

use crate::nvidia::GpuUuid;

const CLEAN_MARK_HEADER: &str = "rvisor-gpu-clean-mark-v1";
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Unique identifier for a schedulable whole GPU or MIG compute slice on a worker.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct GpuSlotKey {
    pub host_minor: u32,
    pub uuid: GpuUuid,
    pub mig_gi_id: Option<u32>,
    pub mig_ci_id: Option<u32>,
}

impl GpuSlotKey {
    /// Key for an assignable whole physical GPU.
    pub const fn whole_gpu(host_minor: u32, uuid: GpuUuid) -> Self {
        Self {
            host_minor,
            uuid,
            mig_gi_id: None,
            mig_ci_id: None,
        }
    }

    /// Key for an assignable MIG GPU Instance / Compute Instance slice.
    pub const fn mig_slice(host_minor: u32, uuid: GpuUuid, gi_id: u32, ci_id: u32) -> Self {
        Self {
            host_minor,
            uuid,
            mig_gi_id: Some(gi_id),
            mig_ci_id: Some(ci_id),
        }
    }

    /// Deterministic filename-safe key used by [`FileCleanMarkStore`].
    pub fn stable_filename(&self) -> String {
        use std::fmt::Write as _;
        let mut hex = String::with_capacity(32);
        for b in self.uuid.as_bytes() {
            let _ = write!(&mut hex, "{b:02x}");
        }
        match (self.mig_gi_id, self.mig_ci_id) {
            (Some(gi), Some(ci)) => format!("gpu-{}-{hex}-gi{gi}-ci{ci}.clean", self.host_minor),
            _ => format!("gpu-{}-{hex}.clean", self.host_minor),
        }
    }
}

/// Why a GPU or MIG slice is currently [`GpuLeaseState::Dirty`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirtyReason {
    /// Worker started without a verified persisted clean mark for this boot.
    ColdStartNoCleanMark,
    /// Previous sandbox exited normally.
    SandboxExited(JobId),
    /// Previous sandbox was forcefully killed mid-computation.
    SandboxKilled(JobId),
    /// Previous sandbox or warden crashed.
    SandboxCrashed(JobId),
    /// Previous scrub attempt failed with a transient error and must be retried.
    ScrubTransientFailure(String),
    /// Card was explicitly released from quarantine for a full re-scrub.
    RecoveredFromFault,
}

/// Lifecycle state of one GPU or MIG slice managed by [`GpuScrubManager`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GpuLeaseState {
    /// Requires scrub + health check before assignment.
    Dirty { reason: DirtyReason },
    /// Currently wiping VRAM / resetting GPU or MIG compute instance state.
    Scrubbing,
    /// Scrub finished; running health-check canary / ECC / Xid verification.
    HealthChecking,
    /// Verified clean and persisted; ready for assignment to the next tenant.
    Clean { generation: u64 },
    /// Actively leased to a running sandbox.
    Assigned { job_id: JobId, generation: u64 },
    /// Quarantined after a failed health check or hardware scrub fault.
    Faulted { reason: String },
}

impl GpuLeaseState {
    pub const fn is_clean(&self) -> bool {
        matches!(self, Self::Clean { .. })
    }

    pub const fn is_dirty(&self) -> bool {
        matches!(self, Self::Dirty { .. })
    }

    pub const fn is_faulted(&self) -> bool {
        matches!(self, Self::Faulted { .. })
    }
}

/// Report returned by a successful [`GpuScrubber::scrub`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScrubReport {
    pub vram_cleared_bytes: u64,
    pub reset_performed: bool,
}

/// Error returned by [`GpuScrubber::scrub`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScrubError {
    /// Transient failure (slot stays `Dirty` for retry).
    Transient(String),
    /// Hardware reset or ECC failure (slot transitions to `Faulted`).
    HardwareFault(String),
}

impl fmt::Display for ScrubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient(msg) => write!(f, "transient scrub failure: {msg}"),
            Self::HardwareFault(msg) => write!(f, "hardware scrub fault: {msg}"),
        }
    }
}

impl std::error::Error for ScrubError {}

/// Report returned by a successful [`GpuHealthChecker::check_health`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HealthReport {
    pub canary_passed: bool,
    pub uncorrectable_ecc_errors: u64,
}

/// Error returned by [`GpuHealthChecker::check_health`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthError {
    pub reason: String,
}

impl HealthError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for HealthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GPU health check failed: {}", self.reason)
    }
}

impl std::error::Error for HealthError {}

/// Errors returned by [`CleanMarkStore`] persistence operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanMarkStoreError {
    pub message: String,
}

impl CleanMarkStoreError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CleanMarkStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "clean-mark store error: {}", self.message)
    }
}

impl std::error::Error for CleanMarkStoreError {}

/// Errors returned by [`GpuScrubManager`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScrubManagerError {
    UnknownSlot(GpuSlotKey),
    NotAssignable {
        slot: GpuSlotKey,
        state: GpuLeaseState,
    },
    InvalidTransition {
        slot: GpuSlotKey,
        from: GpuLeaseState,
        attempted: &'static str,
    },
    JobMismatch {
        slot: GpuSlotKey,
        expected: JobId,
        actual: JobId,
    },
    Store(CleanMarkStoreError),
}

impl fmt::Display for ScrubManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSlot(slot) => write!(f, "unknown GPU slot {:?}", slot),
            Self::NotAssignable { slot, state } => {
                write!(
                    f,
                    "GPU slot {:?} is not assignable in state {:?}",
                    slot, state
                )
            }
            Self::InvalidTransition {
                slot,
                from,
                attempted,
            } => write!(
                f,
                "invalid GPU lease transition `{attempted}` from {:?} on {:?}",
                from, slot
            ),
            Self::JobMismatch {
                slot,
                expected,
                actual,
            } => write!(
                f,
                "GPU slot {:?} assigned to {:?}, not {:?}",
                slot, expected, actual
            ),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ScrubManagerError {}

impl From<CleanMarkStoreError> for ScrubManagerError {
    fn from(err: CleanMarkStoreError) -> Self {
        Self::Store(err)
    }
}

// ---------------------------------------------------------------------------
// Traits: CleanMarkStore, GpuScrubber, GpuHealthChecker
// ---------------------------------------------------------------------------

/// Durable clean-mark storage surviving worker restarts on the same host boot.
pub trait CleanMarkStore {
    /// Verify whether a valid clean mark exists for `(slot, boot_id)` and return
    /// its recorded clean generation if valid.
    fn verify_clean_mark(&self, slot: &GpuSlotKey, boot_id: &str) -> Option<u64>;

    /// Durably persist a clean mark for `(slot, boot_id, generation)`.
    fn write_clean_mark(
        &mut self,
        slot: &GpuSlotKey,
        boot_id: &str,
        generation: u64,
    ) -> Result<(), CleanMarkStoreError>;

    /// Durably remove/invalidate any clean mark for `slot` (must succeed idempotently).
    fn remove_clean_mark(&mut self, slot: &GpuSlotKey) -> Result<(), CleanMarkStoreError>;
}

/// Hardware/driver scrub implementation for clearing tenant VRAM and resetting state.
pub trait GpuScrubber {
    fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError>;
}

/// Post-scrub health checker (Xid / ECC / compute canary verification).
pub trait GpuHealthChecker {
    fn check_health(&mut self, slot: &GpuSlotKey) -> Result<HealthReport, HealthError>;
}

// ---------------------------------------------------------------------------
// CleanMarkStore Implementations (Filesystem & In-Memory)
// ---------------------------------------------------------------------------

/// Crash-safe filesystem-backed [`CleanMarkStore`] using atomic write-sync-rename.
#[derive(Clone, Debug)]
pub struct FileCleanMarkStore {
    dir: PathBuf,
}

impl FileCleanMarkStore {
    /// Open or create a clean-mark directory at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, CleanMarkStoreError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| {
            CleanMarkStoreError::new(format!("failed to create {}: {e}", dir.display()))
        })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn mark_path(&self, slot: &GpuSlotKey) -> PathBuf {
        self.dir.join(slot.stable_filename())
    }
}

impl CleanMarkStore for FileCleanMarkStore {
    fn verify_clean_mark(&self, slot: &GpuSlotKey, boot_id: &str) -> Option<u64> {
        let text = fs::read_to_string(self.mark_path(slot)).ok()?;
        let mut lines = text.lines();
        if lines.next()?.trim() != CLEAN_MARK_HEADER {
            return None;
        }
        let recorded_boot = lines.next()?.strip_prefix("boot_id=")?;
        if recorded_boot != boot_id {
            return None;
        }
        let gen_str = lines.next()?.strip_prefix("generation=")?;
        let generation = gen_str.parse::<u64>().ok()?;
        if generation == u64::MAX || lines.next().is_some() {
            return None;
        }
        Some(generation)
    }

    fn write_clean_mark(
        &mut self,
        slot: &GpuSlotKey,
        boot_id: &str,
        generation: u64,
    ) -> Result<(), CleanMarkStoreError> {
        let final_path = self.mark_path(slot);
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.dir.join(format!(
            ".{}.tmp.{}.{}",
            slot.stable_filename(),
            std::process::id(),
            seq
        ));

        let payload = format!("{CLEAN_MARK_HEADER}\nboot_id={boot_id}\ngeneration={generation}\n");
        let mut file = File::create(&tmp_path).map_err(|e| {
            CleanMarkStoreError::new(format!("create {} failed: {e}", tmp_path.display()))
        })?;
        if let Err(e) = file.write_all(payload.as_bytes()) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(CleanMarkStoreError::new(format!(
                "write {} failed: {e}",
                tmp_path.display()
            )));
        }
        if let Err(e) = file.sync_all() {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(CleanMarkStoreError::new(format!(
                "sync {} failed: {e}",
                tmp_path.display()
            )));
        }
        drop(file);

        fs::rename(&tmp_path, &final_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            CleanMarkStoreError::new(format!(
                "rename {} -> {} failed: {e}",
                tmp_path.display(),
                final_path.display()
            ))
        })?;
        Ok(())
    }

    fn remove_clean_mark(&mut self, slot: &GpuSlotKey) -> Result<(), CleanMarkStoreError> {
        let path = self.mark_path(slot);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CleanMarkStoreError::new(format!(
                "remove {} failed: {e}",
                path.display()
            ))),
        }
    }
}

/// In-memory [`CleanMarkStore`] useful for fast unit tests.
#[derive(Clone, Debug, Default)]
pub struct MemoryCleanMarkStore {
    marks: BTreeMap<GpuSlotKey, (String, u64)>,
}

impl MemoryCleanMarkStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CleanMarkStore for MemoryCleanMarkStore {
    fn verify_clean_mark(&self, slot: &GpuSlotKey, boot_id: &str) -> Option<u64> {
        self.marks
            .get(slot)
            .and_then(|(b, g)| (b == boot_id && *g != u64::MAX).then_some(*g))
    }

    fn write_clean_mark(
        &mut self,
        slot: &GpuSlotKey,
        boot_id: &str,
        generation: u64,
    ) -> Result<(), CleanMarkStoreError> {
        self.marks.insert(*slot, (boot_id.to_owned(), generation));
        Ok(())
    }

    fn remove_clean_mark(&mut self, slot: &GpuSlotKey) -> Result<(), CleanMarkStoreError> {
        self.marks.remove(slot);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// GPU Scrub & Health-Check State Machine
// ---------------------------------------------------------------------------

/// Per-worker GPU / MIG-slice scrub, health-check, and lease state machine.
pub struct GpuScrubManager<S: CleanMarkStore> {
    boot_id: String,
    store: S,
    slots: BTreeMap<GpuSlotKey, GpuLeaseState>,
    next_generation: u64,
}

impl<S: CleanMarkStore> GpuScrubManager<S> {
    /// Initialize inventory on worker startup.
    ///
    /// Every GPU/MIG slot starts [`GpuLeaseState::Dirty`] by default UNLESS
    /// `store.verify_clean_mark(slot, boot_id)` verifies a clean mark written
    /// during the same host boot.
    pub fn new(
        inventory: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        store: S,
    ) -> Self {
        let boot_id = boot_id.into();
        let mut slots = BTreeMap::new();
        let mut max_gen = 0u64;

        for slot in inventory {
            let state = match store.verify_clean_mark(&slot, &boot_id) {
                Some(generation) if generation < u64::MAX => {
                    max_gen = max_gen.max(generation);
                    GpuLeaseState::Clean { generation }
                }
                _ => GpuLeaseState::Dirty {
                    reason: DirtyReason::ColdStartNoCleanMark,
                },
            };
            slots.insert(slot, state);
        }

        Self {
            boot_id,
            store,
            slots,
            next_generation: max_gen.checked_add(1).unwrap_or(1),
        }
    }

    /// Access the underlying clean-mark store.
    pub const fn store(&self) -> &S {
        &self.store
    }

    /// Consume the manager and return its clean-mark store (useful to simulate worker restarts).
    pub fn into_store(self) -> S {
        self.store
    }

    /// Inspect current [`GpuLeaseState`] for `slot`.
    pub fn state(&self, slot: &GpuSlotKey) -> Option<&GpuLeaseState> {
        self.slots.get(slot)
    }

    /// Return all slots currently in [`GpuLeaseState::Clean`].
    pub fn assignable_slots(&self) -> Vec<GpuSlotKey> {
        self.slots
            .iter()
            .filter_map(|(k, v)| v.is_clean().then_some(*k))
            .collect()
    }

    /// Return all slots currently quarantined in [`GpuLeaseState::Faulted`].
    pub fn faulted_slots(&self) -> Vec<GpuSlotKey> {
        self.slots
            .iter()
            .filter_map(|(k, v)| v.is_faulted().then_some(*k))
            .collect()
    }

    /// Assign a `Clean` slot to `job_id`.
    ///
    /// Refuses `Dirty`, `Scrubbing`, `HealthChecking`, `Assigned`, and `Faulted`
    /// slots. Durably removes the persisted clean mark BEFORE transitioning to
    /// [`GpuLeaseState::Assigned`] so a crash mid-run starts `Dirty` on restart.
    pub fn assign(&mut self, slot: &GpuSlotKey, job_id: JobId) -> Result<u64, ScrubManagerError> {
        let current = self
            .slots
            .get(slot)
            .ok_or(ScrubManagerError::UnknownSlot(*slot))?;

        let generation = match *current {
            GpuLeaseState::Clean { generation } => generation,
            ref other => {
                return Err(ScrubManagerError::NotAssignable {
                    slot: *slot,
                    state: other.clone(),
                });
            }
        };

        // Critical durability order: invalidate clean mark BEFORE leasing to tenant!
        self.store.remove_clean_mark(slot)?;
        self.slots
            .insert(*slot, GpuLeaseState::Assigned { job_id, generation });
        Ok(generation)
    }

    /// Release an assigned slot when its sandbox exits normally (`Assigned -> Dirty`).
    pub fn release_on_exit(
        &mut self,
        slot: &GpuSlotKey,
        job_id: JobId,
    ) -> Result<(), ScrubManagerError> {
        self.release_assigned(slot, job_id, DirtyReason::SandboxExited(job_id))
    }

    /// Release an assigned slot when its sandbox is killed mid-computation (`Assigned -> Dirty`).
    pub fn release_on_kill(
        &mut self,
        slot: &GpuSlotKey,
        job_id: JobId,
    ) -> Result<(), ScrubManagerError> {
        self.release_assigned(slot, job_id, DirtyReason::SandboxKilled(job_id))
    }

    /// Release an assigned slot when its sandbox or warden crashes (`Assigned -> Dirty`).
    pub fn release_on_crash(
        &mut self,
        slot: &GpuSlotKey,
        job_id: JobId,
    ) -> Result<(), ScrubManagerError> {
        self.release_assigned(slot, job_id, DirtyReason::SandboxCrashed(job_id))
    }

    fn release_assigned(
        &mut self,
        slot: &GpuSlotKey,
        job_id: JobId,
        reason: DirtyReason,
    ) -> Result<(), ScrubManagerError> {
        let current = self
            .slots
            .get(slot)
            .ok_or(ScrubManagerError::UnknownSlot(*slot))?;
        match *current {
            GpuLeaseState::Assigned { job_id: owner, .. } => {
                if owner != job_id {
                    return Err(ScrubManagerError::JobMismatch {
                        slot: *slot,
                        expected: owner,
                        actual: job_id,
                    });
                }
            }
            ref other => {
                return Err(ScrubManagerError::InvalidTransition {
                    slot: *slot,
                    from: other.clone(),
                    attempted: "release_assigned",
                });
            }
        }
        // Fail-safe ordering: transition in-memory state to Dirty unconditionally
        // BEFORE attempting store cleanup so I/O failures never leave the slot Assigned.
        self.slots.insert(*slot, GpuLeaseState::Dirty { reason });
        self.store.remove_clean_mark(slot)?;
        Ok(())
    }

    /// Transition `Dirty -> Scrubbing`.
    pub fn begin_scrub(&mut self, slot: &GpuSlotKey) -> Result<(), ScrubManagerError> {
        let current = self
            .slots
            .get(slot)
            .ok_or(ScrubManagerError::UnknownSlot(*slot))?;
        if !current.is_dirty() {
            return Err(ScrubManagerError::InvalidTransition {
                slot: *slot,
                from: current.clone(),
                attempted: "begin_scrub",
            });
        }
        self.store.remove_clean_mark(slot)?;
        self.slots.insert(*slot, GpuLeaseState::Scrubbing);
        Ok(())
    }

    /// Complete scrub: `Ok -> HealthChecking`, `Transient -> Dirty`, `HardwareFault -> Faulted`.
    pub fn finish_scrub(
        &mut self,
        slot: &GpuSlotKey,
        outcome: Result<ScrubReport, ScrubError>,
    ) -> Result<GpuLeaseState, ScrubManagerError> {
        let current = self
            .slots
            .get(slot)
            .ok_or(ScrubManagerError::UnknownSlot(*slot))?;
        if !matches!(current, GpuLeaseState::Scrubbing) {
            return Err(ScrubManagerError::InvalidTransition {
                slot: *slot,
                from: current.clone(),
                attempted: "finish_scrub",
            });
        }

        let next = match outcome {
            Ok(_) => GpuLeaseState::HealthChecking,
            Err(ScrubError::Transient(msg)) => GpuLeaseState::Dirty {
                reason: DirtyReason::ScrubTransientFailure(msg),
            },
            Err(ScrubError::HardwareFault(reason)) => GpuLeaseState::Faulted { reason },
        };
        self.slots.insert(*slot, next.clone());
        Ok(next)
    }

    /// Complete health check: `Ok -> persists clean mark -> Clean`, `Err -> Faulted`.
    pub fn finish_health_check(
        &mut self,
        slot: &GpuSlotKey,
        outcome: Result<HealthReport, HealthError>,
    ) -> Result<GpuLeaseState, ScrubManagerError> {
        let current = self
            .slots
            .get(slot)
            .ok_or(ScrubManagerError::UnknownSlot(*slot))?;
        if !matches!(current, GpuLeaseState::HealthChecking) {
            return Err(ScrubManagerError::InvalidTransition {
                slot: *slot,
                from: current.clone(),
                attempted: "finish_health_check",
            });
        }

        match outcome {
            Ok(report) if report.canary_passed && report.uncorrectable_ecc_errors == 0 => {
                let generation = self.next_generation;
                let next_gen = self.next_generation.checked_add(1).ok_or_else(|| {
                    CleanMarkStoreError::new("clean-mark generation counter exhausted")
                })?;
                self.store
                    .write_clean_mark(slot, &self.boot_id, generation)?;
                self.next_generation = next_gen;
                let state = GpuLeaseState::Clean { generation };
                self.slots.insert(*slot, state.clone());
                Ok(state)
            }
            Ok(report) => {
                let reason = if !report.canary_passed {
                    "health check canary failed".to_owned()
                } else {
                    format!(
                        "health check reported {} uncorrectable ECC error(s)",
                        report.uncorrectable_ecc_errors
                    )
                };
                // Fail-safe ordering: quarantine in memory FIRST before removing clean mark.
                let state = GpuLeaseState::Faulted { reason };
                self.slots.insert(*slot, state.clone());
                self.store.remove_clean_mark(slot)?;
                Ok(state)
            }
            Err(err) => {
                // Fail-safe ordering: quarantine in memory FIRST before removing clean mark.
                let state = GpuLeaseState::Faulted { reason: err.reason };
                self.slots.insert(*slot, state.clone());
                self.store.remove_clean_mark(slot)?;
                Ok(state)
            }
        }
    }

    /// Run the full `Dirty -> Scrubbing -> HealthChecking -> Clean | Faulted`
    /// pipeline against `scrubber` and `checker`.
    pub fn scrub_and_health_check(
        &mut self,
        slot: &GpuSlotKey,
        scrubber: &mut dyn GpuScrubber,
        checker: &mut dyn GpuHealthChecker,
    ) -> Result<GpuLeaseState, ScrubManagerError> {
        self.begin_scrub(slot)?;
        let scrub_res = scrubber.scrub(slot);
        let after_scrub = self.finish_scrub(slot, scrub_res)?;
        if !matches!(after_scrub, GpuLeaseState::HealthChecking) {
            return Ok(after_scrub);
        }
        let health_res = checker.check_health(slot);
        self.finish_health_check(slot, health_res)
    }

    /// Operator/admin recovery moving a quarantined `Faulted` card back to `Dirty`
    /// (never directly to `Clean` — it must still pass scrub + health check!).
    pub fn reclaim_faulted_for_rescrub(
        &mut self,
        slot: &GpuSlotKey,
    ) -> Result<(), ScrubManagerError> {
        let current = self
            .slots
            .get(slot)
            .ok_or(ScrubManagerError::UnknownSlot(*slot))?;
        if !current.is_faulted() {
            return Err(ScrubManagerError::InvalidTransition {
                slot: *slot,
                from: current.clone(),
                attempted: "reclaim_faulted_for_rescrub",
            });
        }
        // Fail-safe ordering: update in-memory state before store cleanup.
        self.slots.insert(
            *slot,
            GpuLeaseState::Dirty {
                reason: DirtyReason::RecoveredFromFault,
            },
        );
        self.store.remove_clean_mark(slot)?;
        Ok(())
    }
}

/// Deterministic mock [`GpuScrubber`] with per-slot fault injection.
#[derive(Clone, Debug, Default)]
pub struct MockGpuScrubber {
    pub scrubbed_slots: Vec<GpuSlotKey>,
    pub fail_slots: BTreeMap<GpuSlotKey, ScrubError>,
}

impl MockGpuScrubber {
    pub fn new() -> Self {
        Self::default()
    }
}

impl GpuScrubber for MockGpuScrubber {
    fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
        self.scrubbed_slots.push(*slot);
        if let Some(err) = self.fail_slots.get(slot) {
            return Err(err.clone());
        }
        Ok(ScrubReport {
            vram_cleared_bytes: 80 * 1024 * 1024 * 1024,
            reset_performed: true,
        })
    }
}

/// Deterministic mock [`GpuHealthChecker`] with per-slot fault injection.
#[derive(Clone, Debug, Default)]
pub struct MockGpuHealthChecker {
    pub checked_slots: Vec<GpuSlotKey>,
    pub fail_slots: BTreeMap<GpuSlotKey, HealthError>,
}

impl MockGpuHealthChecker {
    pub fn new() -> Self {
        Self::default()
    }
}

impl GpuHealthChecker for MockGpuHealthChecker {
    fn check_health(&mut self, slot: &GpuSlotKey) -> Result<HealthReport, HealthError> {
        self.checked_slots.push(*slot);
        if let Some(err) = self.fail_slots.get(slot) {
            return Err(err.clone());
        }
        Ok(HealthReport {
            canary_passed: true,
            uncorrectable_ecc_errors: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_to_clean_to_assigned_and_fault_quarantine() {
        let slot = GpuSlotKey::whole_gpu(0, GpuUuid([0xAA; 16]));
        let mut mgr = GpuScrubManager::new([slot], "boot-1", MemoryCleanMarkStore::new());
        assert!(mgr.state(&slot).unwrap().is_dirty());

        // Cannot assign Dirty GPU.
        assert!(matches!(
            mgr.assign(&slot, JobId::new(1, 1)),
            Err(ScrubManagerError::NotAssignable { .. })
        ));

        let mut scrubber = MockGpuScrubber::new();
        let mut checker = MockGpuHealthChecker::new();
        let st = mgr
            .scrub_and_health_check(&slot, &mut scrubber, &mut checker)
            .unwrap();
        assert!(st.is_clean());

        // Assign -> Kill -> Dirty.
        mgr.assign(&slot, JobId::new(1, 1)).unwrap();
        mgr.release_on_kill(&slot, JobId::new(1, 1)).unwrap();
        assert!(mgr.state(&slot).unwrap().is_dirty());

        // Failed health check quarantines the card.
        checker
            .fail_slots
            .insert(slot, HealthError::new("Xid 79 fallen off the bus"));
        let st = mgr
            .scrub_and_health_check(&slot, &mut scrubber, &mut checker)
            .unwrap();
        assert!(st.is_faulted());
        assert!(matches!(
            mgr.assign(&slot, JobId::new(1, 2)),
            Err(ScrubManagerError::NotAssignable { .. })
        ));
    }
}
