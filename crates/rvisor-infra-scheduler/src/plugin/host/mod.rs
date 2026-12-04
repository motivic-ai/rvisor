//! WebAssembly scheduler plugin host (Wasmtime Cranelift JIT).
//!
//! Features:
//! - Safe Rust (`#![forbid(unsafe_code)]`) Wasmtime embedding with fuel metering ON
//!   and a hard 4 MiB linear-memory `StoreLimits` ceiling.
//! - Copy-per-call 64-byte/worker columnar SoA refresh into linear memory.
//! - Pre-call `JobTier` bucketing so `JobTier::OnDemand` invocations NEVER even see
//!   reclaimable workers in linear memory, paired with authoritative host post-validation
//!   against the generated built-in stages and deterministic fallback.
//! - Pre-instantiated & pre-touched standby live atomic plugin swaps (`pack` <-> `spread`)
//!   with zero downtime, zero dropped requests, and zero page-fault jitter.
//! - Parallel background shadow mode with agreement/diff metrics & traces (lazily spawned).
//! - Deterministic batch recording and offline replay.

mod compile;
mod instance;
mod overlay;
mod shadow;

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rvisor_protocol::{JobCreateRequest, JobTier, WorkerId};

use crate::filter::{AffinityTier, BuiltinPolicy, resolve_sticky_target};
use crate::plugin::abi::MAX_PLUGIN_MEMORY_BYTES;
use crate::plugin::replay::{
    BatchPlacementRequest, PlacementDecision, RecordedBatch, ShadowDiffReport, ShadowMetrics,
};
use crate::plugin::trace::{
    BatchDecisionTrace, DECISION_TRACE_SCHEMA_VERSION, FallbackReason, RequestDecisionTrace,
    StageRejectionCounts,
};
use crate::reservations::ReservationTracker;
use crate::stages::unplaceable;
use crate::table::WorkerTable;

pub use compile::{
    CompiledPlugin, builtin_pack_plugin, builtin_spread_plugin, shared_wasmtime_engine,
};
pub use instance::PluginInstance;
pub use overlay::place_batch_native;

use instance::execute_single_wasm_bucket;
use shadow::{ShadowJob, ShadowRunner};

/// Default per-call Wasmtime fuel budget (50M fuel: accommodates large batches while
/// trapping adversarial infinite loops in ~1–2 ms).
pub const DEFAULT_FUEL_BUDGET: u64 = 50_000_000;

/// Maximum retained recent decision traces / shadow reports / recorded batches in memory.
pub(super) const MAX_RETAINED_HISTORY: usize = 256;

/// Maximum table elements permitted inside a plugin `Store` (`StoreLimitsBuilder::table_elements`).
pub(super) const MAX_PLUGIN_TABLE_ELEMENTS: usize = 1024;

/// Upper bound on host diagnostic rejection scan work per unplaced request in exact mode (`k = 0`).
pub(super) const MAX_DIAGNOSTIC_SCAN_WORKERS: usize = 4096;

/// Errors returned while compiling or instantiating a WebAssembly scheduler plugin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginError {
    EngineInit(String),
    CompileFailed(String),
    MissingExport(&'static str),
    InvalidSignature(String),
    InstantiateFailed(String),
    MemoryLimitInvalid(String),
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EngineInit(e) => write!(f, "failed to initialize Wasmtime engine: {e}"),
            Self::CompileFailed(e) => write!(f, "failed to compile Wasm plugin: {e}"),
            Self::MissingExport(name) => write!(f, "Wasm plugin missing required export `{name}`"),
            Self::InvalidSignature(e) => write!(f, "invalid Wasm plugin signature: {e}"),
            Self::InstantiateFailed(e) => write!(f, "failed to instantiate Wasm plugin: {e}"),
            Self::MemoryLimitInvalid(e) => write!(f, "invalid memory limit: {e}"),
        }
    }
}

impl std::error::Error for PluginError {}

/// Configuration for [`PluginHost`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PluginHostConfig {
    /// Per-call Wasmtime fuel budget (fuel metering is ALWAYS enabled).
    pub fuel_budget: u64,
    /// Hard linear-memory ceiling in bytes enforced by `StoreLimits` (capped at 4 MiB by default).
    pub max_memory_bytes: usize,
    /// Candidate sampling budget (`0` = exact full scan; `> 0` = sticky fast-path + `k` samples).
    pub sample_k: u32,
    /// Fallback built-in native policy used when a plugin traps or returns invalid outputs.
    pub fallback_policy: BuiltinPolicy,
    /// Enable structured per-request trace collection.
    pub trace_enabled: bool,
    /// Capture [`RecordedBatch`] snapshots for deterministic offline replay.
    pub recording_enabled: bool,
}

impl Default for PluginHostConfig {
    fn default() -> Self {
        Self {
            fuel_budget: DEFAULT_FUEL_BUDGET,
            max_memory_bytes: MAX_PLUGIN_MEMORY_BYTES,
            sample_k: 0,
            fallback_policy: BuiltinPolicy::Spread,
            trace_enabled: true,
            recording_enabled: false,
        }
    }
}

/// Output of a single batch placement invocation (decisions + structured trace).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchPlacementResult {
    pub decisions: Vec<PlacementDecision>,
    pub trace: BatchDecisionTrace,
}

pub(super) struct ActivePluginSlot {
    pub(super) name: String,
    pub(super) version: u64,
    pub(super) instance: Mutex<PluginInstance>,
}

/// Thread-safe WebAssembly scheduler plugin host supporting fuel/memory enforcement,
/// zero-downtime live atomic swap, parallel shadow mode, recording, and offline replay.
pub struct PluginHost {
    config: RwLock<PluginHostConfig>,
    active: RwLock<Option<Arc<ActivePluginSlot>>>,
    shadow: RwLock<Option<Arc<ActivePluginSlot>>>,
    shadow_runner: ShadowRunner,
    high_water_memory_bytes: AtomicUsize,
    next_batch_id: AtomicU64,
    next_plugin_version: AtomicU64,
    swap_count: AtomicU64,
    traces: Mutex<VecDeque<BatchDecisionTrace>>,
    recordings: Mutex<VecDeque<RecordedBatch>>,
}

impl PluginHost {
    /// Construct a [`PluginHost`] pre-loaded with the built-in compiled `spread.wasm` plugin.
    pub fn with_builtin_spread(config: PluginHostConfig) -> Result<Self, PluginError> {
        Self::with_compiled(config, builtin_spread_plugin().clone())
    }

    /// Construct a [`PluginHost`] pre-loaded with the built-in compiled `pack.wasm` plugin.
    pub fn with_builtin_pack(config: PluginHostConfig) -> Result<Self, PluginError> {
        Self::with_compiled(config, builtin_pack_plugin().clone())
    }

    /// Construct a [`PluginHost`] with no Wasm plugin loaded (pure native default placer).
    pub fn native_only(config: PluginHostConfig) -> Self {
        Self {
            config: RwLock::new(config),
            active: RwLock::new(None),
            shadow: RwLock::new(None),
            shadow_runner: ShadowRunner::new_lazy(),
            high_water_memory_bytes: AtomicUsize::new(0),
            next_batch_id: AtomicU64::new(1),
            next_plugin_version: AtomicU64::new(1),
            swap_count: AtomicU64::new(0),
            traces: Mutex::new(VecDeque::new()),
            recordings: Mutex::new(VecDeque::new()),
        }
    }

    /// Construct a [`PluginHost`] loaded with a pre-compiled [`CompiledPlugin`].
    pub fn with_compiled(
        config: PluginHostConfig,
        compiled: CompiledPlugin,
    ) -> Result<Self, PluginError> {
        let host = Self::native_only(config);
        host.swap_compiled(compiled)?;
        Ok(host)
    }

    /// Compile raw `.wasm` bytes off the hot path, instantiate & pre-touch linear memory,
    /// and atomically swap into the active slot with zero downtime or dropped requests.
    ///
    /// Returns the newly activated monotonic plugin version number.
    pub fn swap_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<u64, PluginError> {
        let compiled = CompiledPlugin::compile(name, wasm_bytes)?;
        self.swap_compiled(compiled)
    }

    /// Atomically swap in a pre-compiled [`CompiledPlugin`] (instantiating, pre-growing to
    /// the shard's high-water working set, and pre-touching linear memory completely off the
    /// hot path before replacing the active pointer).
    pub fn swap_compiled(&self, compiled: CompiledPlugin) -> Result<u64, PluginError> {
        let version = self.next_plugin_version.fetch_add(1, Ordering::Relaxed);
        let max_mem = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .max_memory_bytes;
        let high_water = self.high_water_memory_bytes.load(Ordering::Relaxed);
        let versioned = compiled.with_version(version);
        let name = versioned.name().to_owned();
        let instance =
            PluginInstance::instantiate_with_min_bytes(versioned, max_mem, high_water, true)?;
        let slot = Arc::new(ActivePluginSlot {
            name,
            version,
            instance: Mutex::new(instance),
        });
        {
            let mut active = self.active.write().unwrap_or_else(|e| e.into_inner());
            *active = Some(slot);
        }
        self.swap_count.fetch_add(1, Ordering::Relaxed);
        Ok(version)
    }

    /// Atomically swap to the built-in compiled `pack` Wasm plugin.
    pub fn swap_builtin_pack(&self) -> Result<u64, PluginError> {
        self.swap_compiled(builtin_pack_plugin().clone())
    }

    /// Atomically swap to the built-in compiled `spread` Wasm plugin.
    pub fn swap_builtin_spread(&self) -> Result<u64, PluginError> {
        self.swap_compiled(builtin_spread_plugin().clone())
    }

    /// Return the active plugin's `(name, version)`, or `None` in native-only mode.
    pub fn active_plugin_info(&self) -> Option<(String, u64)> {
        let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|s| (s.name.clone(), s.version))
    }

    /// Total number of completed live plugin swaps.
    pub fn swap_count(&self) -> u64 {
        self.swap_count.load(Ordering::Relaxed)
    }

    /// Install a candidate shadow plugin from raw `.wasm` bytes.
    pub fn set_shadow_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<(), PluginError> {
        let compiled = CompiledPlugin::compile(name, wasm_bytes)?;
        self.set_shadow_compiled(compiled)
    }

    /// Install a pre-compiled candidate shadow plugin (lazily starting the background shadow thread).
    pub fn set_shadow_compiled(&self, compiled: CompiledPlugin) -> Result<(), PluginError> {
        let version = self.next_plugin_version.fetch_add(1, Ordering::Relaxed);
        let max_mem = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .max_memory_bytes;
        let high_water = self.high_water_memory_bytes.load(Ordering::Relaxed);
        let versioned = compiled.with_version(version);
        let name = versioned.name().to_owned();
        let instance =
            PluginInstance::instantiate_with_min_bytes(versioned, max_mem, high_water, true)?;
        let slot = Arc::new(ActivePluginSlot {
            name,
            version,
            instance: Mutex::new(instance),
        });
        self.shadow_runner.ensure_started();
        let mut shadow = self.shadow.write().unwrap_or_else(|e| e.into_inner());
        *shadow = Some(slot);
        Ok(())
    }

    /// Detach any active shadow plugin.
    pub fn clear_shadow_plugin(&self) {
        let mut shadow = self.shadow.write().unwrap_or_else(|e| e.into_inner());
        *shadow = None;
    }

    /// Block until all queued parallel shadow evaluations have finished.
    pub fn flush_shadow(&self) {
        self.shadow_runner.flush();
    }

    /// Read cumulative shadow-mode agreement and fallback metrics.
    pub fn shadow_metrics(&self) -> ShadowMetrics {
        self.shadow_runner.metrics()
    }

    /// Drain all completed shadow diff reports.
    pub fn take_shadow_reports(&self) -> Vec<ShadowDiffReport> {
        self.shadow_runner.take_reports()
    }

    /// Enable or disable deterministic batch recording for offline replay.
    pub fn set_recording_enabled(&self, enabled: bool) {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.recording_enabled = enabled;
    }

    /// Update per-call fuel budget dynamically.
    pub fn set_fuel_budget(&self, fuel_budget: u64) {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.fuel_budget = fuel_budget;
    }

    /// Update `sample_k` candidate sampling setting dynamically.
    pub fn set_sample_k(&self, sample_k: u32) {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.sample_k = sample_k;
    }

    /// Return retained recent [`BatchDecisionTrace`]s (oldest first).
    pub fn recent_traces(&self) -> Vec<BatchDecisionTrace> {
        self.traces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Drain all retained [`RecordedBatch`] snapshots.
    pub fn take_recorded_batches(&self) -> Vec<RecordedBatch> {
        self.recordings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    /// Snapshot retained [`RecordedBatch`] snapshots without draining.
    pub fn recorded_batches(&self) -> Vec<RecordedBatch> {
        self.recordings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Execute one placement batch against `table` + `reservations` at monotonic instant `now`.
    ///
    /// Never panics or hangs on hostile/trapping plugins; always enforces all generated
    /// built-in stages and falls back deterministically to the native placer if needed.
    pub fn place_batch(
        &self,
        table: &WorkerTable,
        reservations: &ReservationTracker,
        requests: &[BatchPlacementRequest],
        seed: u64,
        now: Instant,
    ) -> BatchPlacementResult {
        let batch_id = self.next_batch_id.fetch_add(1, Ordering::Relaxed);
        let cfg = *self.config.read().unwrap_or_else(|e| e.into_inner());
        let active_slot = self
            .active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let shadow_slot = self
            .shadow
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let result = match active_slot {
            Some(slot) => execute_slot_batch(
                &slot,
                table,
                reservations,
                requests,
                seed,
                batch_id,
                now,
                cfg,
                Some(&self.high_water_memory_bytes),
            ),
            None => place_batch_native(
                table,
                reservations,
                requests,
                seed,
                batch_id,
                now,
                cfg.fallback_policy,
                cfg.sample_k,
                cfg.trace_enabled,
                FallbackReason::NoPluginLoaded,
            ),
        };

        if shadow_slot.is_some() || cfg.recording_enabled {
            let recorded = RecordedBatch::capture(
                batch_id,
                table,
                reservations,
                requests,
                seed,
                cfg.sample_k,
                now,
                result.decisions.clone(),
            );
            if let Some(s_slot) = shadow_slot {
                self.shadow_runner.enqueue(ShadowJob {
                    recorded: recorded.clone(),
                    live_plugin_name: result.trace.plugin_name.clone(),
                    live_fuel: result.trace.fuel_consumed,
                    live_latency_ns: result.trace.total_latency_ns,
                    shadow_slot: s_slot,
                    config: cfg,
                });
            }
            if cfg.recording_enabled {
                let mut recs = self.recordings.lock().unwrap_or_else(|e| e.into_inner());
                if recs.len() >= MAX_RETAINED_HISTORY {
                    recs.pop_front();
                }
                recs.push_back(recorded);
            }
        }

        if cfg.trace_enabled {
            let mut tr = self.traces.lock().unwrap_or_else(|e| e.into_inner());
            if tr.len() >= MAX_RETAINED_HISTORY {
                tr.pop_front();
            }
            tr.push_back(result.trace.clone());
        }

        result
    }
}

/// Replay a [`RecordedBatch`] offline against any [`CompiledPlugin`] with deterministic results.
pub fn replay_batch_with_plugin(
    recorded: &RecordedBatch,
    plugin: &CompiledPlugin,
    config: PluginHostConfig,
) -> Result<BatchPlacementResult, PluginError> {
    let mut cfg = config;
    cfg.sample_k = recorded.sample_k;
    let instance = PluginInstance::instantiate(plugin.clone(), cfg.max_memory_bytes, false)?;
    let slot = ActivePluginSlot {
        name: plugin.name().to_owned(),
        version: plugin.version(),
        instance: Mutex::new(instance),
    };
    let now = Instant::now();
    let (table, reservations) = recorded.materialize(now);
    Ok(execute_slot_batch(
        &slot,
        &table,
        &reservations,
        &recorded.requests,
        recorded.seed,
        recorded.batch_id,
        now,
        cfg,
        None,
    ))
}

/// Replay a [`RecordedBatch`] offline against two candidate plugins and return a [`ShadowDiffReport`].
pub fn compare_replay(
    recorded: &RecordedBatch,
    baseline: &CompiledPlugin,
    candidate: &CompiledPlugin,
    config: PluginHostConfig,
) -> Result<ShadowDiffReport, PluginError> {
    let base_res = replay_batch_with_plugin(recorded, baseline, config)?;
    let cand_res = replay_batch_with_plugin(recorded, candidate, config)?;
    Ok(ShadowDiffReport::build(
        recorded.batch_id,
        base_res.trace.plugin_name,
        &base_res.decisions,
        base_res.trace.fuel_consumed,
        base_res.trace.total_latency_ns,
        &cand_res.decisions,
        cand_res.trace,
    ))
}

/// Execute a batch through a compiled [`ActivePluginSlot`], bucketing `OnDemand` requests
/// so `JobTier::OnDemand` invocations NEVER see reclaimable workers in Wasm linear memory,
/// then authoritatively verifying every returned placement against the built-in stages.
#[allow(clippy::too_many_arguments)]
pub(super) fn execute_slot_batch(
    slot: &ActivePluginSlot,
    table: &WorkerTable,
    reservations: &ReservationTracker,
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    cfg: PluginHostConfig,
    high_water_memory_bytes: Option<&AtomicUsize>,
) -> BatchPlacementResult {
    let total_start = Instant::now();
    let w = table.len();
    let b = requests.len();

    if b == 0 {
        return BatchPlacementResult {
            decisions: Vec::new(),
            trace: BatchDecisionTrace {
                schema_version: DECISION_TRACE_SCHEMA_VERSION,
                batch_id,
                plugin_name: slot.name.clone(),
                plugin_version: slot.version,
                seed,
                worker_count: w as u32,
                request_count: 0,
                placed_count: 0,
                fallback_count: 0,
                fuel_budget: cfg.fuel_budget,
                fuel_consumed: 0,
                copy_latency_ns: 0,
                plugin_latency_ns: 0,
                validate_latency_ns: 0,
                total_latency_ns: total_start.elapsed().as_nanos() as u64,
                batch_fallback_reason: FallbackReason::None,
                requests: Vec::new(),
            },
        };
    }

    // Reject unsupported requests before invoking Wasmtime.
    let has_unplaceable = requests.iter().any(|r| unplaceable(&r.request).is_some());
    if has_unplaceable {
        let mut schedulable_indices = Vec::with_capacity(b);
        let mut schedulable_reqs = Vec::with_capacity(b);
        let mut decisions = Vec::with_capacity(b);
        let mut req_traces: Vec<Option<RequestDecisionTrace>> = if cfg.trace_enabled {
            vec![None; b]
        } else {
            Vec::new()
        };

        for (idx, req) in requests.iter().enumerate() {
            match unplaceable(&req.request) {
                None => {
                    schedulable_indices.push(idx);
                    schedulable_reqs.push(req.clone());
                    decisions.push(PlacementDecision {
                        job_id: req.job_id,
                        worker_id: None,
                        affinity_tier: AffinityTier::None,
                        score: -1,
                        fallback_reason: FallbackReason::None,
                    });
                }
                Some(reject) => {
                    decisions.push(PlacementDecision {
                        job_id: req.job_id,
                        worker_id: None,
                        affinity_tier: AffinityTier::None,
                        score: -1,
                        fallback_reason: FallbackReason::None,
                    });
                    if cfg.trace_enabled {
                        let mut sr = StageRejectionCounts::default();
                        sr.record(reject);
                        req_traces[idx] = Some(RequestDecisionTrace {
                            request_index: idx as u32,
                            job_id: req.job_id,
                            candidates_evaluated: 0,
                            stage_rejections: sr,
                            chosen_worker_id: None,
                            affinity_tier: AffinityTier::None,
                            score: -1,
                            fallback_reason: FallbackReason::None,
                        });
                    }
                }
            }
        }

        if schedulable_reqs.is_empty() {
            return BatchPlacementResult {
                decisions,
                trace: BatchDecisionTrace {
                    schema_version: DECISION_TRACE_SCHEMA_VERSION,
                    batch_id,
                    plugin_name: slot.name.clone(),
                    plugin_version: slot.version,
                    seed,
                    worker_count: w as u32,
                    request_count: b as u32,
                    placed_count: 0,
                    fallback_count: 0,
                    fuel_budget: cfg.fuel_budget,
                    fuel_consumed: 0,
                    copy_latency_ns: 0,
                    plugin_latency_ns: 0,
                    validate_latency_ns: 0,
                    total_latency_ns: total_start.elapsed().as_nanos() as u64,
                    batch_fallback_reason: FallbackReason::None,
                    requests: req_traces.into_iter().flatten().collect(),
                },
            };
        }

        let sub_res = execute_slot_batch(
            slot,
            table,
            reservations,
            &schedulable_reqs,
            seed,
            batch_id,
            now,
            cfg,
            high_water_memory_bytes,
        );
        for (local_i, &orig_i) in schedulable_indices.iter().enumerate() {
            decisions[orig_i] = sub_res.decisions[local_i];
            if cfg.trace_enabled
                && let Some(mut tr) = sub_res.trace.requests.get(local_i).cloned()
            {
                tr.request_index = orig_i as u32;
                req_traces[orig_i] = Some(tr);
            }
        }
        return BatchPlacementResult {
            decisions,
            trace: BatchDecisionTrace {
                schema_version: DECISION_TRACE_SCHEMA_VERSION,
                batch_id,
                plugin_name: slot.name.clone(),
                plugin_version: slot.version,
                seed,
                worker_count: w as u32,
                request_count: b as u32,
                placed_count: sub_res.trace.placed_count,
                fallback_count: sub_res.trace.fallback_count,
                fuel_budget: cfg.fuel_budget,
                fuel_consumed: sub_res.trace.fuel_consumed,
                copy_latency_ns: sub_res.trace.copy_latency_ns,
                plugin_latency_ns: sub_res.trace.plugin_latency_ns,
                validate_latency_ns: sub_res.trace.validate_latency_ns,
                total_latency_ns: total_start.elapsed().as_nanos() as u64,
                batch_fallback_reason: sub_res.trace.batch_fallback_reason,
                requests: req_traces.into_iter().flatten().collect(),
            },
        };
    }

    // Check whether requests mix OnDemand and Spot. If homogeneous, run 1 Wasm call;
    // if mixed, bucket OnDemand first (scrubbing all reclaimable workers from linear memory!)
    // then Spot second (with OnDemand placements applied as extra reservations).
    let mut has_on_demand = false;
    let mut has_spot = false;
    for req in requests {
        if req.request.flags.tier().is_ok_and(JobTier::is_reclaimable) {
            has_spot = true;
        } else {
            has_on_demand = true;
        }
    }

    if has_on_demand && has_spot {
        return execute_mixed_tier_buckets(
            slot,
            table,
            reservations,
            requests,
            seed,
            batch_id,
            now,
            cfg,
            high_water_memory_bytes,
            total_start,
        );
    }

    let scrub_reclaimable = has_on_demand;
    execute_single_wasm_bucket(
        slot,
        table,
        reservations,
        &[],
        requests,
        seed,
        batch_id,
        now,
        cfg,
        scrub_reclaimable,
        high_water_memory_bytes,
        total_start,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_mixed_tier_buckets(
    slot: &ActivePluginSlot,
    table: &WorkerTable,
    reservations: &ReservationTracker,
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    cfg: PluginHostConfig,
    high_water_memory_bytes: Option<&AtomicUsize>,
    total_start: Instant,
) -> BatchPlacementResult {
    let mut od_indices = Vec::new();
    let mut od_reqs = Vec::new();
    let mut spot_indices = Vec::new();
    let mut spot_reqs = Vec::new();

    for (idx, req) in requests.iter().enumerate() {
        if req.request.flags.tier().is_ok_and(JobTier::is_reclaimable) {
            spot_indices.push(idx);
            spot_reqs.push(req.clone());
        } else {
            od_indices.push(idx);
            od_reqs.push(req.clone());
        }
    }

    let od_res = execute_single_wasm_bucket(
        slot,
        table,
        reservations,
        &[],
        &od_reqs,
        seed,
        batch_id,
        now,
        cfg,
        true, // Scrub reclaimable workers completely for OnDemand bucket!
        high_water_memory_bytes,
        Instant::now(),
    );

    // Carry accepted OnDemand placements forward as extra reservations for the Spot bucket.
    let mut extra_res: Vec<(usize, &JobCreateRequest)> = Vec::new();
    for (i, dec) in od_res.decisions.iter().enumerate() {
        if let Some(wid) = dec.worker_id
            && let Some(wi) = table.index_of(wid)
        {
            let r = &od_reqs[i].request;
            extra_res.push((wi, r));
        }
    }

    let spot_res = execute_single_wasm_bucket(
        slot,
        table,
        reservations,
        &extra_res,
        &spot_reqs,
        seed,
        batch_id,
        now,
        cfg,
        false,
        high_water_memory_bytes,
        Instant::now(),
    );

    // Reassemble outcomes and traces in original request order.
    let mut decisions = vec![
        PlacementDecision {
            job_id: requests[0].job_id,
            worker_id: None,
            affinity_tier: AffinityTier::None,
            score: -1,
            fallback_reason: FallbackReason::None,
        };
        requests.len()
    ];
    let mut req_traces: Vec<Option<RequestDecisionTrace>> = vec![None; requests.len()];

    for (local_i, &orig_i) in od_indices.iter().enumerate() {
        decisions[orig_i] = od_res.decisions[local_i];
        if let Some(mut tr) = od_res.trace.requests.get(local_i).cloned() {
            tr.request_index = orig_i as u32;
            req_traces[orig_i] = Some(tr);
        }
    }
    for (local_i, &orig_i) in spot_indices.iter().enumerate() {
        decisions[orig_i] = spot_res.decisions[local_i];
        if let Some(mut tr) = spot_res.trace.requests.get(local_i).cloned() {
            tr.request_index = orig_i as u32;
            req_traces[orig_i] = Some(tr);
        }
    }

    let batch_fb = if od_res.trace.batch_fallback_reason.is_fallback() {
        od_res.trace.batch_fallback_reason
    } else {
        spot_res.trace.batch_fallback_reason
    };

    BatchPlacementResult {
        decisions,
        trace: BatchDecisionTrace {
            schema_version: DECISION_TRACE_SCHEMA_VERSION,
            batch_id,
            plugin_name: slot.name.clone(),
            plugin_version: slot.version,
            seed,
            worker_count: table.len() as u32,
            request_count: requests.len() as u32,
            placed_count: od_res.trace.placed_count + spot_res.trace.placed_count,
            fallback_count: od_res.trace.fallback_count + spot_res.trace.fallback_count,
            fuel_budget: cfg.fuel_budget,
            fuel_consumed: od_res
                .trace
                .fuel_consumed
                .saturating_add(spot_res.trace.fuel_consumed),
            copy_latency_ns: od_res
                .trace
                .copy_latency_ns
                .saturating_add(spot_res.trace.copy_latency_ns),
            plugin_latency_ns: od_res
                .trace
                .plugin_latency_ns
                .saturating_add(spot_res.trace.plugin_latency_ns),
            validate_latency_ns: od_res
                .trace
                .validate_latency_ns
                .saturating_add(spot_res.trace.validate_latency_ns),
            total_latency_ns: total_start.elapsed().as_nanos() as u64,
            batch_fallback_reason: batch_fb,
            requests: req_traces.into_iter().flatten().collect(),
        },
    }
}

#[inline]
pub(super) fn resolve_request_sticky(
    table: &WorkerTable,
    item: &BatchPlacementRequest,
) -> (WorkerId, u32, u32, u16) {
    let r = &item.request;
    let remembered = if r.affinity_hint.worker_id != 0 {
        table.locality_of(r.affinity_hint.worker_id)
    } else {
        None
    };
    resolve_sticky_target(r, item.preferred_vpc_id, remembered)
}

#[cfg(test)]
use overlay::{SparseCapacityOverlay, count_builtin_rejections};
#[cfg(test)]
use rvisor_protocol::GpuKind;
#[cfg(test)]
mod tests;
