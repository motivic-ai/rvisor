//! WebAssembly scheduler plugin host (`M5 C4`, Wasmtime Cranelift JIT).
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

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rvisor_protocol::{GpuKind, JobCreateRequest, JobTier, WorkerId};
use wasmtime::{
    Config, Engine, Instance, Memory, Module, ResourceLimiter, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc,
};

use crate::filter::{
    AffinityTier, BuiltinPolicy, classify_affinity, compute_placement_score, resolve_sticky_target,
};
use crate::plugin::abi::{
    ABI_EXCLUSION_LEN, ABI_OUT_LEN, ABI_REQUEST_LEN, ABI_RESERVATION_LEN, ABI_TRACE_LEN,
    AbiExclusion, AbiPlaceOut, AbiPlaceRequest, AbiPlaceTrace, AbiReservation, BatchMemoryLayout,
    MAX_PLUGIN_MEMORY_BYTES, NO_WORKER_IDX, PLACE_HEADER_LEN, PLACE_HEADER_OFFSET,
    REQ_FLAG_IS_RESUME, REQ_FLAG_IS_SPOT, REQ_FLAG_REGION_PINNED,
};
use crate::plugin::replay::{
    BatchPlacementRequest, PlacementDecision, RecordedBatch, ShadowDiffReport, ShadowMetrics,
};
use crate::plugin::trace::{
    BatchDecisionTrace, DECISION_TRACE_SCHEMA_VERSION, FallbackReason, RequestDecisionTrace,
    StageRejectionCounts,
};
use crate::plugin::wasm_gen::{build_pack_plugin_wasm, build_spread_plugin_wasm};
use crate::reservations::ReservationTracker;
use crate::stages::{StageContext, run_builtin_stages, unplaceable};
use crate::table::{REGION_FLAG_HOST_ELIGIBLE, REGION_FLAG_RECLAIMABLE, WorkerTable};

/// Default per-call Wasmtime fuel budget (50M fuel: accommodates large batches while
/// trapping adversarial infinite loops in ~1–2 ms).
pub const DEFAULT_FUEL_BUDGET: u64 = 50_000_000;

/// Maximum retained recent decision traces / shadow reports / recorded batches in memory.
const MAX_RETAINED_HISTORY: usize = 256;

/// Maximum table elements permitted inside a plugin `Store` (`StoreLimitsBuilder::table_elements`).
const MAX_PLUGIN_TABLE_ELEMENTS: usize = 1024;

/// Upper bound on host diagnostic rejection scan work per unplaced request in exact mode (`k = 0`).
const MAX_DIAGNOSTIC_SCAN_WORKERS: usize = 4096;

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

/// Shared process-wide Wasmtime engine configured with fuel metering ON and multi-memory OFF.
pub fn shared_wasmtime_engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut cfg = Config::new();
        cfg.consume_fuel(true);
        cfg.wasm_multi_memory(false);
        Engine::new(&cfg).expect("initialize Wasmtime engine with fuel metering")
    })
}

/// Lazily compiled built-in `pack` plugin sharing [`shared_wasmtime_engine`].
pub fn builtin_pack_plugin() -> &'static CompiledPlugin {
    static PACK: OnceLock<CompiledPlugin> = OnceLock::new();
    PACK.get_or_init(|| {
        CompiledPlugin::compile_on_engine(
            shared_wasmtime_engine().clone(),
            "pack",
            1,
            &build_pack_plugin_wasm(),
        )
        .expect("compile built-in pack.wasm")
    })
}

/// Lazily compiled built-in `spread` plugin sharing [`shared_wasmtime_engine`].
pub fn builtin_spread_plugin() -> &'static CompiledPlugin {
    static SPREAD: OnceLock<CompiledPlugin> = OnceLock::new();
    SPREAD.get_or_init(|| {
        CompiledPlugin::compile_on_engine(
            shared_wasmtime_engine().clone(),
            "spread",
            1,
            &build_spread_plugin_wasm(),
        )
        .expect("compile built-in spread.wasm")
    })
}

/// Pre-compiled, immutable WebAssembly plugin module ready for zero-downtime instantiation.
#[derive(Clone)]
pub struct CompiledPlugin {
    name: String,
    version: u64,
    engine: Engine,
    module: Module,
    has_mutable_state: bool,
}

impl fmt::Debug for CompiledPlugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPlugin")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("has_mutable_state", &self.has_mutable_state)
            .finish()
    }
}

impl CompiledPlugin {
    /// Compile raw `.wasm` bytes using the shared fuel-metered Wasmtime engine.
    pub fn compile(name: impl Into<String>, wasm_bytes: &[u8]) -> Result<Self, PluginError> {
        Self::compile_on_engine(shared_wasmtime_engine().clone(), name, 1, wasm_bytes)
    }

    /// Compile raw `.wasm` bytes on a specific [`Engine`].
    pub fn compile_on_engine(
        engine: Engine,
        name: impl Into<String>,
        version: u64,
        wasm_bytes: &[u8],
    ) -> Result<Self, PluginError> {
        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| PluginError::CompileFailed(e.to_string()))?;
        // Validate required exports up front before entering any hot path.
        let mut has_memory = false;
        let mut has_place = false;
        for exp in module.exports() {
            match exp.name() {
                "memory" => has_memory = true,
                "place" => has_place = true,
                _ => {}
            }
        }
        if !has_memory {
            return Err(PluginError::MissingExport("memory"));
        }
        if !has_place {
            return Err(PluginError::MissingExport("place"));
        }
        let has_mutable_state = detect_mutable_globals_or_tables(wasm_bytes);
        Ok(Self {
            name: name.into(),
            version,
            engine,
            module,
            has_mutable_state,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Returns `true` if the Wasm module declares any table or mutable global that could
    /// retain state across calls unless re-instantiated.
    pub fn has_mutable_state(&self) -> bool {
        self.has_mutable_state
    }

    pub fn with_version(&self, version: u64) -> Self {
        Self {
            name: self.name.clone(),
            version,
            engine: self.engine.clone(),
            module: self.module.clone(),
            has_mutable_state: self.has_mutable_state,
        }
    }
}

/// Inspect a validated WebAssembly binary's Table (id 4) and Global (id 6) sections to
/// detect whether the module can retain mutable non-linear-memory state across calls.
/// Conservative on unrecognized encodings (returns `true` so the host resets the instance).
fn detect_mutable_globals_or_tables(bytes: &[u8]) -> bool {
    fn read_uleb32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
        let mut val = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let b = *bytes.get(*pos)?;
            *pos += 1;
            val |= ((b & 0x7F) as u32).checked_shl(shift)?;
            if (b & 0x80) == 0 {
                return Some(val);
            }
            shift += 7;
        }
        None
    }

    fn skip_sleb(bytes: &[u8], pos: &mut usize, max_bytes: usize) -> Option<()> {
        for _ in 0..max_bytes {
            let b = *bytes.get(*pos)?;
            *pos += 1;
            if (b & 0x80) == 0 {
                return Some(());
            }
        }
        None
    }

    if bytes.len() < 8 || &bytes[..8] != b"\0asm\x01\x00\x00\x00" {
        return true;
    }
    let mut pos = 8usize;
    while pos < bytes.len() {
        let sec_id = bytes[pos];
        pos += 1;
        let Some(sec_len) = read_uleb32(bytes, &mut pos) else {
            return true;
        };
        let Some(sec_end) = pos.checked_add(sec_len as usize) else {
            return true;
        };
        if sec_end > bytes.len() {
            return true;
        }
        let sec = &bytes[pos..sec_end];
        match sec_id {
            // Table section: any table can be mutated via `table.set`/`table.grow`.
            4 => {
                let mut sp = 0usize;
                match read_uleb32(sec, &mut sp) {
                    Some(0) => {}
                    _ => return true,
                }
            }
            // Global section: reject/flag any mutable global (`mut == 1`) or complex init expr.
            6 => {
                let mut sp = 0usize;
                let Some(count) = read_uleb32(sec, &mut sp) else {
                    return true;
                };
                for _ in 0..count {
                    let Some(&_valtype) = sec.get(sp) else {
                        return true;
                    };
                    sp += 1;
                    let Some(&mutability) = sec.get(sp) else {
                        return true;
                    };
                    sp += 1;
                    if mutability != 0 {
                        return true;
                    }
                    // Skip simple constant init expression terminated by `0x0B` (`end`).
                    let Some(&op) = sec.get(sp) else {
                        return true;
                    };
                    sp += 1;
                    match op {
                        0x41 => {
                            if skip_sleb(sec, &mut sp, 5).is_none() {
                                return true;
                            }
                        }
                        0x42 => {
                            if skip_sleb(sec, &mut sp, 10).is_none() {
                                return true;
                            }
                        }
                        0x43 => {
                            sp = sp.saturating_add(4);
                        }
                        0x44 => {
                            sp = sp.saturating_add(8);
                        }
                        0x23 => {
                            if read_uleb32(sec, &mut sp).is_none() {
                                return true;
                            }
                        }
                        0xD0 => {
                            sp = sp.saturating_add(1);
                        }
                        _ => return true,
                    }
                    if sec.get(sp) != Some(&0x0B) {
                        return true;
                    }
                    sp += 1;
                }
            }
            _ => {}
        }
        pos = sec_end;
    }
    false
}

/// Per-store resource limiter wrapping `wasmtime::StoreLimits` so memory and table
/// growth denials are strictly enforced and classified as [`FallbackReason::MemoryLimitExceeded`].
struct PluginStoreData {
    limits: StoreLimits,
    memory_limit_denied: bool,
}

impl ResourceLimiter for PluginStoreData {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let allowed = self.limits.memory_growing(current, desired, maximum)?;
        if !allowed {
            self.memory_limit_denied = true;
        }
        Ok(allowed)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.memory_limit_denied = true;
        self.limits.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let allowed = self.limits.table_growing(current, desired, maximum)?;
        if !allowed {
            self.memory_limit_denied = true;
        }
        Ok(allowed)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.memory_limit_denied = true;
        self.limits.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.limits.instances()
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn memories(&self) -> usize {
        self.limits.memories()
    }
}

type PlaceFn = TypedFunc<(i32, i32, i32, i32, i64, i32, i32), i32>;

/// Reusable per-shard Wasmtime `Store` + `Instance` with pre-touched linear memory.
pub struct PluginInstance {
    plugin: CompiledPlugin,
    max_memory_bytes: usize,
    store: Store<PluginStoreData>,
    memory: Memory,
    place_fn: PlaceFn,
}

impl PluginInstance {
    /// Instantiate `plugin` with strict `max_memory_bytes` `StoreLimits` and pre-touch
    /// linear memory off the hot path to avoid first-batch minor page-fault jitter.
    pub fn instantiate(
        plugin: CompiledPlugin,
        max_memory_bytes: usize,
        pretouch: bool,
    ) -> Result<Self, PluginError> {
        Self::instantiate_with_min_bytes(plugin, max_memory_bytes, 0, pretouch)
    }

    /// Instantiate `plugin`, optionally pre-growing linear memory up to `min_memory_bytes`
    /// (capped at `max_memory_bytes`) and pre-touching every 4 KiB page off the hot path.
    pub fn instantiate_with_min_bytes(
        plugin: CompiledPlugin,
        max_memory_bytes: usize,
        min_memory_bytes: usize,
        pretouch: bool,
    ) -> Result<Self, PluginError> {
        if max_memory_bytes == 0 || max_memory_bytes > MAX_PLUGIN_MEMORY_BYTES {
            return Err(PluginError::MemoryLimitInvalid(format!(
                "max_memory_bytes ({max_memory_bytes}) must be in 1..={MAX_PLUGIN_MEMORY_BYTES}"
            )));
        }
        let limits = StoreLimitsBuilder::new()
            .memory_size(max_memory_bytes)
            .table_elements(MAX_PLUGIN_TABLE_ELEMENTS)
            .instances(1)
            .memories(1)
            .tables(2)
            .build();
        let mut store = Store::new(
            &plugin.engine,
            PluginStoreData {
                limits,
                memory_limit_denied: false,
            },
        );
        store.limiter(|data| data);
        // Fail closed if fuel metering is not enabled on the underlying Wasmtime engine.
        store
            .set_fuel(1_000_000)
            .map_err(|e| PluginError::EngineInit(format!("fuel metering unavailable: {e}")))?;

        let instance = Instance::new(&mut store, &plugin.module, &[])
            .map_err(|e| PluginError::InstantiateFailed(e.to_string()))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or(PluginError::MissingExport("memory"))?;
        let place_fn = instance
            .get_typed_func::<(i32, i32, i32, i32, i64, i32, i32), i32>(&mut store, "place")
            .map_err(|e| PluginError::InvalidSignature(e.to_string()))?;

        let target_bytes = min_memory_bytes.min(max_memory_bytes);
        let current_bytes = memory.data_size(&store);
        if target_bytes > current_bytes {
            let delta_pages = (target_bytes - current_bytes).div_ceil(65_536) as u64;
            let _ = memory.grow(&mut store, delta_pages);
            store.data_mut().memory_limit_denied = false;
        }

        if pretouch {
            let mem = memory.data_mut(&mut store);
            // Touch one byte per 4 KiB page off the hot path so live swaps suffer zero fault spike.
            for off in (0..mem.len()).step_by(4096) {
                mem[off] = 0;
            }
        }

        Ok(Self {
            plugin,
            max_memory_bytes,
            store,
            memory,
            place_fn,
        })
    }

    pub fn plugin(&self) -> &CompiledPlugin {
        &self.plugin
    }

    /// Directly measure the pure contiguous `copy_from_slice` of `table` into this
    /// instance's linear memory (benchmark primitive).
    pub fn copy_worker_table_only(&mut self, table: &WorkerTable) -> usize {
        let len = table.soa_byte_len();
        let start = PLACE_HEADER_OFFSET + PLACE_HEADER_LEN;
        let aligned = (start + 63) & !63;
        let required = aligned + len;
        let current_bytes = self.memory.data_size(&self.store);
        if required > current_bytes {
            let delta_pages = (required - current_bytes).div_ceil(65_536) as u64;
            self.memory
                .grow(&mut self.store, delta_pages)
                .expect("grow linear memory for worker table copy");
        }
        let mem = self.memory.data_mut(&mut self.store);
        assert!(
            required <= mem.len(),
            "worker table ({len} B) exceeds linear memory ({} B)",
            mem.len()
        );
        table.copy_soa_into(&mut mem[aligned..aligned + len]);
        len
    }

    /// Re-instantiate a fresh clean `Store`+`Instance` from the already-compiled `Module`
    /// so mutated globals, tables, or memory cannot taint later batches.
    fn reset_after_trap(&mut self) {
        if let Ok(fresh) = Self::instantiate(self.plugin.clone(), self.max_memory_bytes, false) {
            *self = fresh;
        }
    }
}

struct ActivePluginSlot {
    name: String,
    version: u64,
    instance: Mutex<PluginInstance>,
}

struct ShadowJob {
    recorded: RecordedBatch,
    live_plugin_name: String,
    live_fuel: u64,
    live_latency_ns: u64,
    shadow_slot: Arc<ActivePluginSlot>,
    config: PluginHostConfig,
}

struct ShadowQueueState {
    jobs: VecDeque<ShadowJob>,
    in_flight: usize,
    shutdown: bool,
    metrics: ShadowMetrics,
    reports: VecDeque<ShadowDiffReport>,
}

/// Persistent background runner executing shadow plugins in parallel on cloned batch inputs.
/// Lazily spawns its worker thread only when shadow mode is actually enabled.
struct ShadowRunner {
    state: Arc<(Mutex<ShadowQueueState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl ShadowRunner {
    fn new_lazy() -> Self {
        let state = Arc::new((
            Mutex::new(ShadowQueueState {
                jobs: VecDeque::new(),
                in_flight: 0,
                shutdown: false,
                metrics: ShadowMetrics::default(),
                reports: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        Self {
            state,
            thread: Mutex::new(None),
        }
    }

    fn ensure_started(&self) {
        let mut handle_guard = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if handle_guard.is_some() {
            return;
        }
        let (lock, _) = &*self.state;
        if lock.lock().unwrap_or_else(|e| e.into_inner()).shutdown {
            return;
        }
        let worker_state = Arc::clone(&self.state);
        let handle = thread::Builder::new()
            .name("rvisor-sched-shadow".into())
            .spawn(move || run_shadow_loop(worker_state))
            .expect("spawn scheduler shadow thread");
        *handle_guard = Some(handle);
    }

    fn enqueue(&self, job: ShadowJob) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return;
        }
        // Keep queue bounded so a very slow candidate shadow plugin never OOMs the host.
        if guard.jobs.len() >= MAX_RETAINED_HISTORY {
            guard.jobs.pop_front();
        }
        guard.jobs.push_back(job);
        cv.notify_one();
    }

    fn flush(&self) {
        if self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while (!guard.jobs.is_empty() || guard.in_flight > 0) && !guard.shutdown {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn metrics(&self) -> ShadowMetrics {
        let (lock, _) = &*self.state;
        lock.lock().unwrap_or_else(|e| e.into_inner()).metrics
    }

    fn take_reports(&self) -> Vec<ShadowDiffReport> {
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.reports.drain(..).collect()
    }
}

impl Drop for ShadowRunner {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.jobs.clear();
            cv.notify_all();
        }
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

fn run_shadow_loop(state: Arc<(Mutex<ShadowQueueState>, Condvar)>) {
    let (lock, cv) = &*state;
    loop {
        let job = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = guard.jobs.pop_front() {
                    guard.in_flight += 1;
                    break job;
                }
                if guard.shutdown {
                    return;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let now = Instant::now();
        let (table, reservations) = job.recorded.materialize(now);
        let shadow_res = execute_slot_batch(
            &job.shadow_slot,
            &table,
            &reservations,
            &job.recorded.requests,
            job.recorded.seed,
            job.recorded.batch_id,
            now,
            job.config,
            None,
        );
        let report = ShadowDiffReport::build(
            job.recorded.batch_id,
            job.live_plugin_name,
            &job.recorded.live_outcomes,
            job.live_fuel,
            job.live_latency_ns,
            &shadow_res.decisions,
            shadow_res.trace,
        );

        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.metrics.record(&report);
            if guard.reports.len() >= MAX_RETAINED_HISTORY {
                guard.reports.pop_front();
            }
            guard.reports.push_back(report);
            guard.in_flight = guard.in_flight.saturating_sub(1);
            cv.notify_all();
        }
    }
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
fn execute_slot_batch(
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
fn resolve_request_sticky(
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

#[allow(clippy::too_many_arguments)]
fn execute_single_wasm_bucket(
    slot: &ActivePluginSlot,
    table: &WorkerTable,
    reservations: &ReservationTracker,
    extra_reserved: &[(usize, &JobCreateRequest)],
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    cfg: PluginHostConfig,
    scrub_reclaimable: bool,
    high_water_memory_bytes: Option<&AtomicUsize>,
    total_start: Instant,
) -> BatchPlacementResult {
    let w = table.len();
    let b = requests.len();

    // 1. Project reservations and exclusions to dense worker indices.
    let mut abi_reserved: Vec<AbiReservation> = Vec::new();
    for (wid, totals) in reservations.iter_nonzero_totals() {
        if let Some(wi) = table.index_of(wid) {
            abi_reserved.push(AbiReservation {
                worker_idx: wi as u32,
                cpu_millis: totals.cpu_millis,
                memory_mib: totals.memory_mib,
                active_jobs: totals.active_jobs,
            });
        }
    }
    for &(wi, req) in extra_reserved {
        abi_reserved.push(AbiReservation {
            worker_idx: wi as u32,
            cpu_millis: req.cpu_millis,
            memory_mib: req.memory_mib,
            active_jobs: 1,
        });
    }

    let mut abi_requests: Vec<AbiPlaceRequest> = Vec::with_capacity(b);
    let mut resolved_targets: Vec<(WorkerId, u32, u32, u16)> = Vec::with_capacity(b);
    let mut abi_excluded: Vec<AbiExclusion> = Vec::new();

    for (req_idx, item) in requests.iter().enumerate() {
        let r = &item.request;
        let (pref_wid, pref_vpc, pref_az, pref_reg) = resolve_request_sticky(table, item);
        resolved_targets.push((pref_wid, pref_vpc, pref_az, pref_reg));
        let pref_wi = if pref_wid != 0 {
            table
                .index_of(pref_wid)
                .map_or(NO_WORKER_IDX, |idx| idx as u32)
        } else {
            NO_WORKER_IDX
        };

        let mut pref_rf = pref_reg as u32;
        if r.flags.tier().is_ok_and(JobTier::is_reclaimable) {
            pref_rf |= REQ_FLAG_IS_SPOT;
        }
        if r.flags.region_pinned() {
            pref_rf |= REQ_FLAG_REGION_PINNED;
        }
        if matches!(r.flags.mode(), rvisor_protocol::CreateMode::Resume) {
            pref_rf |= REQ_FLAG_IS_RESUME;
        }

        let excl_start = abi_excluded.len() as u32;
        for &ex_wid in &item.excluded_workers {
            if let Some(ex_wi) = table.index_of(ex_wid) {
                abi_excluded.push(AbiExclusion {
                    req_idx: req_idx as u32,
                    worker_idx: ex_wi as u32,
                });
            }
        }
        let excl_len = (abi_excluded.len() as u32) - excl_start;

        abi_requests.push(AbiPlaceRequest {
            cpu_millis: r.cpu_millis,
            memory_mib: r.memory_mib,
            shape_class: r.shape_class,
            preferred_worker_idx: pref_wi,
            preferred_vpc_id: pref_vpc,
            preferred_az_id: pref_az,
            pref_region_flags: pref_rf,
            excluded_start: excl_start,
            excluded_len: excl_len,
            reserved_pad: 0,
        });
    }

    let Some(layout) = BatchMemoryLayout::compute(
        w,
        b,
        abi_reserved.len(),
        abi_excluded.len(),
        cfg.max_memory_bytes,
    ) else {
        return place_batch_native_with_extra(
            table,
            reservations,
            extra_reserved,
            requests,
            seed,
            batch_id,
            now,
            cfg.fallback_policy,
            cfg.sample_k,
            cfg.trace_enabled,
            FallbackReason::MemoryLimitExceeded,
            &slot.name,
            slot.version,
            cfg.fuel_budget,
            0,
            0,
            0,
            total_start,
        );
    };

    if let Some(hw) = high_water_memory_bytes {
        hw.fetch_max(layout.end_off, Ordering::Relaxed);
    }

    // 2. Copy columnar SoA table + inputs into Wasm linear memory and invoke `place`.
    let copy_start = Instant::now();
    let (copy_ns, plugin_ns, fuel_consumed, call_outcome) = {
        let mut inst_guard = slot.instance.lock().unwrap_or_else(|e| e.into_inner());
        let inst = &mut *inst_guard;
        inst.store.data_mut().memory_limit_denied = false;

        // Grow linear memory if initial pages are smaller than needed (still bounded by 4 MiB StoreLimits).
        let current_bytes = inst.memory.data_size(&inst.store);
        if layout.end_off > current_bytes {
            let delta_bytes = layout.end_off - current_bytes;
            let delta_pages = delta_bytes.div_ceil(65_536) as u64;
            if inst.memory.grow(&mut inst.store, delta_pages).is_err() {
                drop(inst_guard);
                return place_batch_native_with_extra(
                    table,
                    reservations,
                    extra_reserved,
                    requests,
                    seed,
                    batch_id,
                    now,
                    cfg.fallback_policy,
                    cfg.sample_k,
                    cfg.trace_enabled,
                    FallbackReason::MemoryLimitExceeded,
                    &slot.name,
                    slot.version,
                    cfg.fuel_budget,
                    0,
                    copy_start.elapsed().as_nanos() as u64,
                    0,
                    total_start,
                );
            }
        }

        let mem_bytes_before = inst.memory.data_size(&inst.store);
        {
            let mem = inst.memory.data_mut(&mut inst.store);
            // Enforce pure-function isolation across reused calls: zero the 4 KiB scratch/static
            // region before PlaceHeader, the output/trace region, and all tail bytes past `end_off`.
            mem[0..PLACE_HEADER_OFFSET].fill(0);
            layout.write_header(mem, cfg.sample_k, cfg.trace_enabled, seed);
            table.copy_soa_into(
                &mut mem[layout.workers_off..layout.workers_off + layout.workers_len],
            );

            // Fast-path: when `table` is synced, eligibility inputs have not changed since
            // `refresh_host_eligibility`, and no worker's lease has expired by `now`,
            // `REGION_FLAG_HOST_ELIGIBLE` bits are already exact in the copied SoA buffer!
            let rf_base = layout.workers_off + layout.col_offsets.region_flags;
            let cpu_base = layout.workers_off + layout.col_offsets.free_cpu_millis;
            let mem_base = layout.workers_off + layout.col_offsets.free_memory_mib;
            let wid_base = layout.workers_off + layout.col_offsets.worker_id;

            if table.needs_eligibility_rescan(now) {
                for idx in 0..w {
                    let rf_orig = table.region_flags[idx];
                    let draining = (rf_orig & crate::table::REGION_FLAG_DRAINING) != 0;
                    let reclaimable = (rf_orig & REGION_FLAG_RECLAIMABLE) != 0;
                    let host_ok =
                        table.host_meta[idx].passes_host_liveness_and_guardrails(draining, now);
                    if scrub_reclaimable && reclaimable {
                        let off4 = idx * 4;
                        let off8 = idx * 8;
                        let scrubbed_rf = rf_orig & !REGION_FLAG_HOST_ELIGIBLE;
                        mem[rf_base + off4..rf_base + off4 + 4]
                            .copy_from_slice(&scrubbed_rf.to_le_bytes());
                        mem[cpu_base + off4..cpu_base + off4 + 4]
                            .copy_from_slice(&0u32.to_le_bytes());
                        mem[mem_base + off4..mem_base + off4 + 4]
                            .copy_from_slice(&0u32.to_le_bytes());
                        mem[wid_base + off8..wid_base + off8 + 8]
                            .copy_from_slice(&0u64.to_le_bytes());
                    } else if !host_ok && (rf_orig & REGION_FLAG_HOST_ELIGIBLE) != 0 {
                        let off4 = idx * 4;
                        let cleared = rf_orig & !REGION_FLAG_HOST_ELIGIBLE;
                        mem[rf_base + off4..rf_base + off4 + 4]
                            .copy_from_slice(&cleared.to_le_bytes());
                    } else if host_ok && (rf_orig & REGION_FLAG_HOST_ELIGIBLE) == 0 {
                        let off4 = idx * 4;
                        let set = rf_orig | REGION_FLAG_HOST_ELIGIBLE;
                        mem[rf_base + off4..rf_base + off4 + 4].copy_from_slice(&set.to_le_bytes());
                    }
                }
            } else if scrub_reclaimable {
                // O(reclaimable) scrub so OnDemand invocations NEVER see reclaimable workers.
                for &idx in table.reclaimable_indices() {
                    let off4 = idx * 4;
                    let off8 = idx * 8;
                    let scrubbed_rf = table.region_flags[idx] & !REGION_FLAG_HOST_ELIGIBLE;
                    mem[rf_base + off4..rf_base + off4 + 4]
                        .copy_from_slice(&scrubbed_rf.to_le_bytes());
                    mem[cpu_base + off4..cpu_base + off4 + 4].copy_from_slice(&0u32.to_le_bytes());
                    mem[mem_base + off4..mem_base + off4 + 4].copy_from_slice(&0u32.to_le_bytes());
                    mem[wid_base + off8..wid_base + off8 + 8].copy_from_slice(&0u64.to_le_bytes());
                }
            }

            for (i, r) in abi_requests.iter().enumerate() {
                let off = layout.requests_off + i * ABI_REQUEST_LEN;
                r.write_le(&mut mem[off..off + ABI_REQUEST_LEN]);
            }
            for (i, r) in abi_reserved.iter().enumerate() {
                let off = layout.reserved_off + i * ABI_RESERVATION_LEN;
                r.write_le(&mut mem[off..off + ABI_RESERVATION_LEN]);
            }
            for (i, ex) in abi_excluded.iter().enumerate() {
                let off = layout.excluded_off + i * ABI_EXCLUSION_LEN;
                ex.write_le(&mut mem[off..off + ABI_EXCLUSION_LEN]);
            }
            mem[layout.out_off..layout.end_off].fill(0);
            if layout.end_off < mem.len() {
                mem[layout.end_off..].fill(0);
            }
        }
        let copy_ns = copy_start.elapsed().as_nanos() as u64;

        // Fail closed if fuel metering cannot be armed for this invocation.
        if inst.store.set_fuel(cfg.fuel_budget).is_err() {
            inst.reset_after_trap();
            (copy_ns, 0, 0, Err(FallbackReason::OutOfFuel))
        } else {
            let plugin_start = Instant::now();
            let res = inst.place_fn.call(
                &mut inst.store,
                (
                    layout.requests_off as i32,
                    layout.workers_off as i32,
                    layout.reserved_off as i32,
                    layout.excluded_off as i32,
                    seed as i64,
                    layout.out_off as i32,
                    layout.trace_off as i32,
                ),
            );
            let plugin_ns = plugin_start.elapsed().as_nanos() as u64;
            let remaining_fuel = inst.store.get_fuel().unwrap_or(0);
            let fuel_consumed = cfg.fuel_budget.saturating_sub(remaining_fuel);
            let mem_denied = inst.store.data().memory_limit_denied;

            match res {
                Ok(_) if !mem_denied => {
                    let mem = inst.memory.data(&inst.store);
                    let mut outs = Vec::with_capacity(b);
                    let mut traces = Vec::with_capacity(if cfg.trace_enabled { b } else { 0 });
                    for i in 0..b {
                        let o_off = layout.out_off + i * ABI_OUT_LEN;
                        outs.push(AbiPlaceOut::read_le(&mem[o_off..o_off + ABI_OUT_LEN]));
                        if cfg.trace_enabled {
                            let t_off = layout.trace_off + i * ABI_TRACE_LEN;
                            traces.push(AbiPlaceTrace::read_le(&mem[t_off..t_off + ABI_TRACE_LEN]));
                        }
                    }
                    let mem_bytes_after = inst.memory.data_size(&inst.store);
                    // Reset instance if module declares mutable globals/tables or grew linear memory.
                    if inst.plugin.has_mutable_state() || mem_bytes_after > mem_bytes_before {
                        inst.reset_after_trap();
                    }
                    (copy_ns, plugin_ns, fuel_consumed, Ok((outs, traces)))
                }
                Ok(_) => {
                    // Plugin triggered StoreLimits denial (`memory.grow` or `table.grow` refused) without trapping.
                    inst.reset_after_trap();
                    (
                        copy_ns,
                        plugin_ns,
                        fuel_consumed,
                        Err(FallbackReason::MemoryLimitExceeded),
                    )
                }
                Err(err) => {
                    let reason = classify_wasm_error(&err, mem_denied);
                    inst.reset_after_trap();
                    (copy_ns, plugin_ns, fuel_consumed, Err(reason))
                }
            }
        }
    };

    let (outs, plugin_traces) = match call_outcome {
        Ok(pair) => pair,
        Err(reason) => {
            return place_batch_native_with_extra(
                table,
                reservations,
                extra_reserved,
                requests,
                seed,
                batch_id,
                now,
                cfg.fallback_policy,
                cfg.sample_k,
                cfg.trace_enabled,
                reason,
                &slot.name,
                slot.version,
                cfg.fuel_budget,
                fuel_consumed,
                copy_ns,
                plugin_ns,
                total_start,
            );
        }
    };

    // 3. Authoritative host post-validation against all generated built-in filter stages!
    //    Uses a sparse capacity overlay (`O(R + B)`) instead of cloning 3 * W columns (`240 KiB` at W=20k).
    let val_start = Instant::now();
    let mut overlay = SparseCapacityOverlay::with_capacity(abi_reserved.len() + b);
    for r in &abi_reserved {
        let wi = r.worker_idx as usize;
        if wi < w {
            overlay.spend(wi, r.cpu_millis, r.memory_mib, r.active_jobs);
        }
    }

    for &(wi, req) in extra_reserved {
        overlay.spend_gpus(wi, req);
    }
    let mut decisions = Vec::with_capacity(b);
    let mut req_traces = Vec::with_capacity(if cfg.trace_enabled { b } else { 0 });
    let mut placed_count = 0u32;
    let mut fallback_count = 0u32;

    for (i, item) in requests.iter().enumerate() {
        let out = outs[i];
        let p_tr = plugin_traces.get(i).copied().unwrap_or_default();
        let req = &item.request;
        let tier_res = req.flags.tier().map_err(|_| ());
        let (pref_wid, pref_vpc, pref_az, pref_reg) = resolved_targets[i];

        let validation_res: Result<Option<(usize, WorkerId, AffinityTier)>, FallbackReason> =
            match out.status {
                0 => Ok(None),
                1 => {
                    let wi = out.worker_idx as usize;
                    if wi >= w || table.worker_id[wi] != out.worker_id || out.worker_id == 0 {
                        Err(FallbackReason::InvalidPluginOutput)
                    } else {
                        let (eff_cpu, eff_mem, _) = overlay.effective(table, wi);
                        let row = table.row(wi);
                        let meta = table.host_meta[wi];
                        let ctx = StageContext {
                            free_gpus: overlay.free_gpus(table, wi, &item.request),
                            worker: &row,
                            arch: meta.arch,
                            page_size_bytes: meta.page_size_bytes,
                            user_va_bits: meta.user_va_bits,
                            vivid: meta.vivid,
                            vivid_partial_restore: meta.vivid_partial_restore,
                            connected: meta.connected,
                            lease_expired: now >= meta.lease_expires_at,
                            effective_free_cpu_millis: eff_cpu,
                            effective_free_memory_mib: eff_mem,
                            request: req,
                            request_tier: tier_res,
                            excluded: item.excluded_workers.contains(&row.worker_id),
                            resolved_pinned_region: pref_reg,
                        };
                        match run_builtin_stages(&ctx) {
                            Ok(()) => {
                                // Authoritatively classify affinity on the host regardless of `trace_enabled`.
                                let affinity = classify_affinity(
                                    row.worker_id,
                                    row.vpc_id,
                                    row.az_id,
                                    row.region_id,
                                    pref_wid,
                                    pref_vpc,
                                    pref_az,
                                    pref_reg,
                                );
                                Ok(Some((wi, row.worker_id, affinity)))
                            }
                            Err(rej) => Err(FallbackReason::HostValidationRejected(rej)),
                        }
                    }
                }
                _ => Err(FallbackReason::InvalidPluginOutput),
            };

        match validation_res {
            Ok(Some((wi, wid, affinity))) => {
                overlay.spend_job(wi, req);
                placed_count += 1;

                decisions.push(PlacementDecision {
                    job_id: item.job_id,
                    worker_id: Some(wid),
                    affinity_tier: affinity,
                    score: p_tr.best_score,
                    fallback_reason: FallbackReason::None,
                });

                if cfg.trace_enabled {
                    let sr = StageRejectionCounts {
                        other_filter: p_tr.rejected_filter,
                        capacity: p_tr.rejected_capacity,
                        ..Default::default()
                    };
                    req_traces.push(RequestDecisionTrace {
                        request_index: i as u32,
                        job_id: item.job_id,
                        candidates_evaluated: p_tr.candidates_checked,
                        stage_rejections: sr,
                        chosen_worker_id: Some(wid),
                        affinity_tier: affinity,
                        score: p_tr.best_score,
                        fallback_reason: FallbackReason::None,
                    });
                }
            }
            Ok(None) => {
                decisions.push(PlacementDecision {
                    job_id: item.job_id,
                    worker_id: None,
                    affinity_tier: AffinityTier::None,
                    score: -1,
                    fallback_reason: FallbackReason::None,
                });
                if cfg.trace_enabled {
                    // Avoid O(B * W) host amplification in sampled mode; in exact mode cap diagnostic scans.
                    let (sr, checked) = if cfg.sample_k > 0 {
                        (
                            StageRejectionCounts {
                                other_filter: p_tr.rejected_filter,
                                capacity: p_tr.rejected_capacity,
                                ..Default::default()
                            },
                            p_tr.candidates_checked,
                        )
                    } else {
                        let scan_cap = w.min(MAX_DIAGNOSTIC_SCAN_WORKERS);
                        let sr = count_builtin_rejections(
                            table, &overlay, item, pref_reg, now, scan_cap,
                        );
                        (sr, p_tr.candidates_checked.max(scan_cap as u32))
                    };
                    req_traces.push(RequestDecisionTrace {
                        request_index: i as u32,
                        job_id: item.job_id,
                        candidates_evaluated: checked,
                        stage_rejections: sr,
                        chosen_worker_id: None,
                        affinity_tier: AffinityTier::None,
                        score: -1,
                        fallback_reason: FallbackReason::None,
                    });
                }
            }
            Err(fb_reason) => {
                // Host rejected plugin's choice -> deterministically re-place via built-in native placer!
                fallback_count += 1;
                let (dec, tr) = place_single_native(
                    table,
                    &mut overlay,
                    item,
                    i as u32,
                    seed,
                    now,
                    cfg.fallback_policy,
                    fb_reason,
                );
                if dec.worker_id.is_some() {
                    placed_count += 1;
                }
                decisions.push(dec);
                if cfg.trace_enabled {
                    req_traces.push(tr);
                }
            }
        }
    }

    // If host post-validation rejected any plugin output, reset the reused instance so a
    // misbehaving module returning `Ok(_)` with invalid placements cannot leave poisoned state.
    if fallback_count > 0 {
        let mut inst_guard = slot.instance.lock().unwrap_or_else(|e| e.into_inner());
        inst_guard.reset_after_trap();
    }

    let validate_ns = val_start.elapsed().as_nanos() as u64;
    BatchPlacementResult {
        decisions,
        trace: BatchDecisionTrace {
            schema_version: DECISION_TRACE_SCHEMA_VERSION,
            batch_id,
            plugin_name: slot.name.clone(),
            plugin_version: slot.version,
            seed,
            worker_count: w as u32,
            request_count: b as u32,
            placed_count,
            fallback_count,
            fuel_budget: cfg.fuel_budget,
            fuel_consumed,
            copy_latency_ns: copy_ns,
            plugin_latency_ns: plugin_ns,
            validate_latency_ns: validate_ns,
            total_latency_ns: total_start.elapsed().as_nanos() as u64,
            batch_fallback_reason: FallbackReason::None,
            requests: req_traces,
        },
    }
}

fn classify_wasm_error(err: &wasmtime::Error, memory_limit_denied: bool) -> FallbackReason {
    if memory_limit_denied {
        return FallbackReason::MemoryLimitExceeded;
    }
    if let Some(trap) = err.downcast_ref::<Trap>() {
        return match trap {
            Trap::OutOfFuel => FallbackReason::OutOfFuel,
            Trap::MemoryOutOfBounds | Trap::HeapMisaligned => FallbackReason::MemoryLimitExceeded,
            _ => FallbackReason::PluginTrap,
        };
    }
    let msg = err.to_string();
    if msg.contains("fuel") {
        FallbackReason::OutOfFuel
    } else if msg.contains("memory") {
        FallbackReason::MemoryLimitExceeded
    } else {
        FallbackReason::PluginTrap
    }
}

/// Pure-Rust native batch placer running the built-in stages with the exact
/// same scoring, sticky restore affinity, sampling, and deterministic tie-breaking as the
/// compiled `pack.wasm` / `spread.wasm` plugins.
#[allow(clippy::too_many_arguments)]
pub fn place_batch_native(
    table: &WorkerTable,
    reservations: &ReservationTracker,
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    policy: BuiltinPolicy,
    sample_k: u32,
    trace_enabled: bool,
    reason: FallbackReason,
) -> BatchPlacementResult {
    let name = match policy {
        BuiltinPolicy::Pack => "native:pack",
        BuiltinPolicy::Spread => "native:spread",
    };
    place_batch_native_with_extra(
        table,
        reservations,
        &[],
        requests,
        seed,
        batch_id,
        now,
        policy,
        sample_k,
        trace_enabled,
        reason,
        name,
        0,
        0,
        0,
        0,
        0,
        Instant::now(),
    )
}

/// Sparse O(R + B) per-batch capacity overlay avoiding cloning `3 * W` columns
/// (`240 KiB` at `W = 20,000`) on every placement batch.
struct SparseCapacityOverlay {
    gpu_jobs: HashMap<usize, Vec<(GpuKind, u16)>>,
    deltas: HashMap<usize, (u32, u32, u32)>,
}

impl SparseCapacityOverlay {
    fn with_capacity(cap: usize) -> Self {
        Self {
            deltas: HashMap::with_capacity(cap),
            gpu_jobs: HashMap::new(),
        }
    }

    fn spend_job(&mut self, wi: usize, req: &JobCreateRequest) {
        self.spend(wi, req.cpu_millis, req.memory_mib, 1);
        self.spend_gpus(wi, req);
    }

    fn spend_gpus(&mut self, wi: usize, req: &JobCreateRequest) {
        if req.gpu_count > 0 {
            self.gpu_jobs
                .entry(wi)
                .or_default()
                .push((req.gpu_kind, req.gpu_count));
        }
    }

    fn free_gpus(&self, table: &WorkerTable, wi: usize, req: &JobCreateRequest) -> u16 {
        if req.gpu_count == 0 {
            return 0;
        }
        table.free_gpus(
            wi,
            req.gpu_kind,
            self.gpu_jobs.get(&wi).map_or(&[], Vec::as_slice),
        )
    }

    #[inline]
    fn spend(&mut self, wi: usize, cpu: u32, mem: u32, jobs: u32) {
        let entry = self.deltas.entry(wi).or_insert((0, 0, 0));
        entry.0 = entry.0.saturating_add(cpu);
        entry.1 = entry.1.saturating_add(mem);
        entry.2 = entry.2.saturating_add(jobs);
    }

    #[inline]
    fn effective(&self, table: &WorkerTable, wi: usize) -> (u32, u32, u32) {
        let base_cpu = table.free_cpu_millis[wi];
        let base_mem = table.free_memory_mib[wi];
        let base_active = table.active_jobs[wi];
        if self.deltas.is_empty() {
            return (base_cpu, base_mem, base_active);
        }
        match self.deltas.get(&wi) {
            Some(&(sc, sm, sj)) => (
                base_cpu.saturating_sub(sc),
                base_mem.saturating_sub(sm),
                base_active.saturating_add(sj),
            ),
            None => (base_cpu, base_mem, base_active),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn place_batch_native_with_extra(
    table: &WorkerTable,
    reservations: &ReservationTracker,
    extra_reserved: &[(usize, &JobCreateRequest)],
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    policy: BuiltinPolicy,
    sample_k: u32,
    trace_enabled: bool,
    reason: FallbackReason,
    plugin_name: &str,
    plugin_version: u64,
    fuel_budget: u64,
    fuel_consumed: u64,
    copy_latency_ns: u64,
    plugin_latency_ns: u64,
    total_start: Instant,
) -> BatchPlacementResult {
    // Align mixed-tier (`OnDemand` + `Spot`) bucket ordering identically with `execute_slot_batch`
    // so native fallback and shadow comparisons agree bit-for-bit with Wasm plugins.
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
        return place_mixed_tier_native_buckets(
            table,
            reservations,
            extra_reserved,
            requests,
            seed,
            batch_id,
            now,
            policy,
            sample_k,
            trace_enabled,
            reason,
            plugin_name,
            plugin_version,
            fuel_budget,
            fuel_consumed,
            copy_latency_ns,
            plugin_latency_ns,
            total_start,
        );
    }

    place_batch_native_single_bucket(
        table,
        reservations,
        extra_reserved,
        requests,
        seed,
        batch_id,
        now,
        policy,
        sample_k,
        trace_enabled,
        reason,
        plugin_name,
        plugin_version,
        fuel_budget,
        fuel_consumed,
        copy_latency_ns,
        plugin_latency_ns,
        total_start,
    )
}

#[allow(clippy::too_many_arguments)]
fn place_mixed_tier_native_buckets(
    table: &WorkerTable,
    reservations: &ReservationTracker,
    extra_reserved: &[(usize, &JobCreateRequest)],
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    policy: BuiltinPolicy,
    sample_k: u32,
    trace_enabled: bool,
    reason: FallbackReason,
    plugin_name: &str,
    plugin_version: u64,
    fuel_budget: u64,
    fuel_consumed: u64,
    copy_latency_ns: u64,
    plugin_latency_ns: u64,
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

    let od_res = place_batch_native_single_bucket(
        table,
        reservations,
        extra_reserved,
        &od_reqs,
        seed,
        batch_id,
        now,
        policy,
        sample_k,
        trace_enabled,
        reason,
        plugin_name,
        plugin_version,
        fuel_budget,
        fuel_consumed,
        copy_latency_ns,
        plugin_latency_ns,
        Instant::now(),
    );

    let mut combined_extra = Vec::with_capacity(extra_reserved.len() + od_reqs.len());
    combined_extra.extend_from_slice(extra_reserved);
    for (i, dec) in od_res.decisions.iter().enumerate() {
        if let Some(wid) = dec.worker_id
            && let Some(wi) = table.index_of(wid)
        {
            let r = &od_reqs[i].request;
            combined_extra.push((wi, r));
        }
    }

    let spot_res = place_batch_native_single_bucket(
        table,
        reservations,
        &combined_extra,
        &spot_reqs,
        seed,
        batch_id,
        now,
        policy,
        sample_k,
        trace_enabled,
        reason,
        plugin_name,
        plugin_version,
        0,
        0,
        0,
        0,
        Instant::now(),
    );

    let mut decisions = vec![
        PlacementDecision {
            job_id: requests[0].job_id,
            worker_id: None,
            affinity_tier: AffinityTier::None,
            score: -1,
            fallback_reason: reason,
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

    BatchPlacementResult {
        decisions,
        trace: BatchDecisionTrace {
            schema_version: DECISION_TRACE_SCHEMA_VERSION,
            batch_id,
            plugin_name: plugin_name.to_owned(),
            plugin_version,
            seed,
            worker_count: table.len() as u32,
            request_count: requests.len() as u32,
            placed_count: od_res.trace.placed_count + spot_res.trace.placed_count,
            fallback_count: od_res.trace.fallback_count + spot_res.trace.fallback_count,
            fuel_budget,
            fuel_consumed,
            copy_latency_ns,
            plugin_latency_ns,
            validate_latency_ns: od_res
                .trace
                .validate_latency_ns
                .saturating_add(spot_res.trace.validate_latency_ns),
            total_latency_ns: total_start.elapsed().as_nanos() as u64,
            batch_fallback_reason: reason,
            requests: req_traces.into_iter().flatten().collect(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn place_batch_native_single_bucket(
    table: &WorkerTable,
    reservations: &ReservationTracker,
    extra_reserved: &[(usize, &JobCreateRequest)],
    requests: &[BatchPlacementRequest],
    seed: u64,
    batch_id: u64,
    now: Instant,
    policy: BuiltinPolicy,
    sample_k: u32,
    trace_enabled: bool,
    reason: FallbackReason,
    plugin_name: &str,
    plugin_version: u64,
    fuel_budget: u64,
    fuel_consumed: u64,
    copy_latency_ns: u64,
    plugin_latency_ns: u64,
    total_start: Instant,
) -> BatchPlacementResult {
    let val_start = Instant::now();
    let w = table.len();
    let b = requests.len();

    let mut overlay =
        SparseCapacityOverlay::with_capacity(reservations.total_count() + extra_reserved.len() + b);
    for (wid, totals) in reservations.iter_nonzero_totals() {
        if let Some(wi) = table.index_of(wid) {
            overlay.spend(wi, totals.cpu_millis, totals.memory_mib, totals.active_jobs);
        }
    }
    for &(wi, req) in extra_reserved {
        if wi < w {
            overlay.spend_job(wi, req);
        }
    }

    let mut rng: u64 = if seed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        seed
    };
    let use_sample = sample_k > 0 && (sample_k as usize) < w;

    let mut decisions = Vec::with_capacity(b);
    let mut req_traces = Vec::with_capacity(if trace_enabled { b } else { 0 });
    let mut placed_count = 0u32;

    for (req_idx, item) in requests.iter().enumerate() {
        let (dec, tr) = if use_sample {
            place_single_native_sampled(
                table,
                &mut overlay,
                item,
                req_idx as u32,
                seed,
                &mut rng,
                sample_k as usize,
                now,
                policy,
                reason,
            )
        } else {
            place_single_native(
                table,
                &mut overlay,
                item,
                req_idx as u32,
                seed,
                now,
                policy,
                reason,
            )
        };
        if dec.worker_id.is_some() {
            placed_count += 1;
        }
        decisions.push(dec);
        if trace_enabled {
            req_traces.push(tr);
        }
    }

    let validate_ns = val_start.elapsed().as_nanos() as u64;
    let fallback_count = if reason.is_fallback() { b as u32 } else { 0 };

    BatchPlacementResult {
        decisions,
        trace: BatchDecisionTrace {
            schema_version: DECISION_TRACE_SCHEMA_VERSION,
            batch_id,
            plugin_name: plugin_name.to_owned(),
            plugin_version,
            seed,
            worker_count: w as u32,
            request_count: b as u32,
            placed_count,
            fallback_count,
            fuel_budget,
            fuel_consumed,
            copy_latency_ns,
            plugin_latency_ns,
            validate_latency_ns: validate_ns,
            total_latency_ns: total_start.elapsed().as_nanos() as u64,
            batch_fallback_reason: reason,
            requests: req_traces,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn place_single_native(
    table: &WorkerTable,
    overlay: &mut SparseCapacityOverlay,
    item: &BatchPlacementRequest,
    req_idx: u32,
    seed: u64,
    now: Instant,
    policy: BuiltinPolicy,
    fallback_reason: FallbackReason,
) -> (PlacementDecision, RequestDecisionTrace) {
    let w = table.len();
    let req = &item.request;
    let tier_res = req.flags.tier().map_err(|_| ());
    let (pref_wid, pref_vpc, pref_az, pref_reg) = resolve_request_sticky(table, item);

    let mut rejections = StageRejectionCounts::default();
    let mut best: Option<(usize, WorkerId, AffinityTier, i64)> = None;

    for wi in 0..w {
        let (eff_cpu, eff_mem, eff_active) = overlay.effective(table, wi);
        let row = table.row(wi);
        let meta = table.host_meta[wi];
        let ctx = StageContext {
            free_gpus: overlay.free_gpus(table, wi, &item.request),
            worker: &row,
            arch: meta.arch,
            page_size_bytes: meta.page_size_bytes,
            user_va_bits: meta.user_va_bits,
            vivid: meta.vivid,
            vivid_partial_restore: meta.vivid_partial_restore,
            connected: meta.connected,
            lease_expired: now >= meta.lease_expires_at,
            effective_free_cpu_millis: eff_cpu,
            effective_free_memory_mib: eff_mem,
            request: req,
            request_tier: tier_res,
            excluded: item.excluded_workers.contains(&row.worker_id),
            resolved_pinned_region: pref_reg,
        };
        if let Err(rej) = run_builtin_stages(&ctx) {
            rejections.record(rej);
            continue;
        }
        let tier = tier_res.expect("validated by job_tier stage");
        let affinity = classify_affinity(
            row.worker_id,
            row.vpc_id,
            row.az_id,
            row.region_id,
            pref_wid,
            pref_vpc,
            pref_az,
            pref_reg,
        );
        let score = compute_placement_score(
            policy,
            affinity,
            tier,
            row.is_reclaimable(),
            eff_cpu,
            row.total_cpu_millis,
            eff_mem,
            row.total_memory_mib,
            eff_active,
            req.cpu_millis,
            req.memory_mib,
            row.worker_id,
            seed,
            req_idx,
        );
        let better = match best {
            None => true,
            Some((_, best_wid, _, best_score)) => {
                score > best_score || (score == best_score && seed == 0 && row.worker_id < best_wid)
            }
        };
        if better {
            best = Some((wi, row.worker_id, affinity, score));
        }
    }

    finalize_single_native(
        overlay,
        item,
        req_idx,
        w as u32,
        rejections,
        best,
        fallback_reason,
    )
}

#[allow(clippy::too_many_arguments)]
fn place_single_native_sampled(
    table: &WorkerTable,
    overlay: &mut SparseCapacityOverlay,
    item: &BatchPlacementRequest,
    req_idx: u32,
    seed: u64,
    rng: &mut u64,
    sample_k: usize,
    now: Instant,
    policy: BuiltinPolicy,
    fallback_reason: FallbackReason,
) -> (PlacementDecision, RequestDecisionTrace) {
    let w = table.len();
    let req = &item.request;
    let tier_res = req.flags.tier().map_err(|_| ());
    let (pref_wid, pref_vpc, pref_az, pref_reg) = resolve_request_sticky(table, item);
    let pref_wi = if pref_wid != 0 {
        table.index_of(pref_wid)
    } else {
        None
    };

    let total_iters = sample_k + usize::from(pref_wi.is_some());
    let mut rejections = StageRejectionCounts::default();
    let mut best: Option<(usize, WorkerId, AffinityTier, i64)> = None;

    for iter in 0..total_iters {
        let wi = if iter == 0
            && let Some(pwi) = pref_wi
        {
            pwi
        } else {
            let mut x = *rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            *rng = x;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) % (w as u64)) as usize
        };

        let (eff_cpu, eff_mem, eff_active) = overlay.effective(table, wi);
        let row = table.row(wi);
        let meta = table.host_meta[wi];
        let ctx = StageContext {
            free_gpus: overlay.free_gpus(table, wi, &item.request),
            worker: &row,
            arch: meta.arch,
            page_size_bytes: meta.page_size_bytes,
            user_va_bits: meta.user_va_bits,
            vivid: meta.vivid,
            vivid_partial_restore: meta.vivid_partial_restore,
            connected: meta.connected,
            lease_expired: now >= meta.lease_expires_at,
            effective_free_cpu_millis: eff_cpu,
            effective_free_memory_mib: eff_mem,
            request: req,
            request_tier: tier_res,
            excluded: item.excluded_workers.contains(&row.worker_id),
            resolved_pinned_region: pref_reg,
        };
        if let Err(rej) = run_builtin_stages(&ctx) {
            rejections.record(rej);
            continue;
        }
        let tier = tier_res.expect("validated by job_tier stage");
        let affinity = classify_affinity(
            row.worker_id,
            row.vpc_id,
            row.az_id,
            row.region_id,
            pref_wid,
            pref_vpc,
            pref_az,
            pref_reg,
        );
        let score = compute_placement_score(
            policy,
            affinity,
            tier,
            row.is_reclaimable(),
            eff_cpu,
            row.total_cpu_millis,
            eff_mem,
            row.total_memory_mib,
            eff_active,
            req.cpu_millis,
            req.memory_mib,
            row.worker_id,
            seed,
            req_idx,
        );
        let better = match best {
            None => true,
            Some((_, best_wid, _, best_score)) => {
                score > best_score || (score == best_score && seed == 0 && row.worker_id < best_wid)
            }
        };
        if better {
            best = Some((wi, row.worker_id, affinity, score));
        }
    }

    finalize_single_native(
        overlay,
        item,
        req_idx,
        total_iters as u32,
        rejections,
        best,
        fallback_reason,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_single_native(
    overlay: &mut SparseCapacityOverlay,
    item: &BatchPlacementRequest,
    req_idx: u32,
    candidates_evaluated: u32,
    stage_rejections: StageRejectionCounts,
    best: Option<(usize, WorkerId, AffinityTier, i64)>,
    fallback_reason: FallbackReason,
) -> (PlacementDecision, RequestDecisionTrace) {
    let (chosen_worker_id, affinity_tier, score) = if let Some((wi, wid, aff, sc)) = best {
        overlay.spend_job(wi, &item.request);
        (Some(wid), aff, sc)
    } else {
        (None, AffinityTier::None, -1)
    };

    let dec = PlacementDecision {
        job_id: item.job_id,
        worker_id: chosen_worker_id,
        affinity_tier,
        score,
        fallback_reason,
    };
    let tr = RequestDecisionTrace {
        request_index: req_idx,
        job_id: item.job_id,
        candidates_evaluated,
        stage_rejections,
        chosen_worker_id,
        affinity_tier,
        score,
        fallback_reason,
    };
    (dec, tr)
}

fn count_builtin_rejections(
    table: &WorkerTable,
    overlay: &SparseCapacityOverlay,
    item: &BatchPlacementRequest,
    resolved_pinned_region: u16,
    now: Instant,
    max_workers: usize,
) -> StageRejectionCounts {
    let mut counts = StageRejectionCounts::default();
    let tier_res = item.request.flags.tier().map_err(|_| ());
    let limit = table.len().min(max_workers);
    for wi in 0..limit {
        let (eff_cpu, eff_mem, _) = overlay.effective(table, wi);
        let row = table.row(wi);
        let meta = table.host_meta[wi];
        let ctx = StageContext {
            free_gpus: overlay.free_gpus(table, wi, &item.request),
            worker: &row,
            arch: meta.arch,
            page_size_bytes: meta.page_size_bytes,
            user_va_bits: meta.user_va_bits,
            vivid: meta.vivid,
            vivid_partial_restore: meta.vivid_partial_restore,
            connected: meta.connected,
            lease_expired: now >= meta.lease_expires_at,
            effective_free_cpu_millis: eff_cpu,
            effective_free_memory_mib: eff_mem,
            request: &item.request,
            request_tier: tier_res,
            excluded: item.excluded_workers.contains(&row.worker_id),
            resolved_pinned_region,
        };
        if let Err(rej) = run_builtin_stages(&ctx) {
            counts.record(rej);
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, HostArch,
        JobCreateRequest, JobId, JobKind, PreemptionOutcome, RECORD_VERSION,
    };

    use crate::plugin::wasm_gen::{
        build_hostile_bypass_wasm, build_infinite_loop_wasm, build_oom_plugin_wasm,
    };
    use crate::stages::FilterReject;
    use crate::table::{WorkerHostMeta, WorkerRow};

    fn make_req(seq: u64, tier: JobTier, cpu: u32, mem: u32, shape: u32) -> BatchPlacementRequest {
        BatchPlacementRequest::new(
            JobId::new(0, seq),
            JobCreateRequest {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                record_version: RECORD_VERSION,
                blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                kind: JobKind::Sandbox,
                runtime: rvisor_protocol::JobRuntime::Rvisor,
                shape_class: shape,
                tenant_id: 1,
                request_id: [seq as u8; 16],
                manifest_digest: [0; 32],
                spec_digest: [0x11; 32],
                cpu_millis: cpu,
                memory_mib: mem,
                deadline_unix_ms: 9_999_999_999,
                flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
                policy_id: 0,
                affinity_hint: AffinityHint::default(),
                job_id: JobId::ZERO,
                batch_start_deadline_unix_ms: match tier {
                    JobTier::Batch => 9_999_999_999,
                    JobTier::OnDemand | JobTier::Spot => 0,
                },
                expected_incarnation: 0,
                environment_id: 0,
                mesh_ids: [0; 4],
                attribution_id: [0; 16],
                origin_request_id: [0; 16],
            },
        )
    }

    #[test]
    fn gpu_batch_debits_the_last_card_across_native_and_wasm_tier_buckets() {
        let now = Instant::now();
        let mut table = WorkerTable::new();
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
        table.upsert(
            WorkerRow {
                worker_id: 1,
                lease_term: 1,
                shape_class: 1,
                free_cpu_millis: 4000,
                total_cpu_millis: 4000,
                free_memory_mib: 4096,
                total_memory_mib: 4096,
                ..Default::default()
            },
            meta,
        );
        table.set_worker_gpu_classes(1, 1, &[]);
        table.sync_soa_bytes();
        let reservations = ReservationTracker::new(0);
        let wasm = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();
        for second in [JobTier::OnDemand, JobTier::Spot] {
            let mut requests = [
                make_req(1, JobTier::OnDemand, 125, 256, 1),
                make_req(2, second, 125, 256, 1),
            ];
            for r in &mut requests {
                r.request.gpu_count = 1;
            }
            for result in [
                wasm.place_batch(&table, &reservations, &requests, 1, now),
                place_batch_native(
                    &table,
                    &reservations,
                    &requests,
                    1,
                    0,
                    now,
                    BuiltinPolicy::Spread,
                    0,
                    true,
                    FallbackReason::None,
                ),
            ] {
                assert_eq!(result.decisions[0].worker_id, Some(1));
                assert_eq!(result.decisions[1].worker_id, None);
            }
        }
    }

    #[test]
    fn vivid_restore_filters_sticky_native_samples_and_validates_wasm_choices() {
        let now = Instant::now();
        let mut table = WorkerTable::new();
        let mut meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
        for worker_id in 1..=2 {
            meta.vivid = true;
            meta.vivid_partial_restore = worker_id == 2;
            table.upsert(
                WorkerRow {
                    worker_id,
                    lease_term: 1,
                    shape_class: 1,
                    free_cpu_millis: 4000,
                    total_cpu_millis: 4000,
                    free_memory_mib: 8192,
                    total_memory_mib: 8192,
                    ..Default::default()
                },
                meta,
            );
        }
        table.sync_soa_bytes();
        let reservations = ReservationTracker::new(0);
        let mut req = make_req(1, JobTier::OnDemand, 500, 256, 1);
        req.request.runtime = rvisor_protocol::JobRuntime::Vivid;
        req.request.manifest_digest = [9; 32];
        req.request.affinity_hint.worker_id = 1;
        let requests = [req];
        let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();
        for (index, expected) in [
            (
                0,
                FallbackReason::HostValidationRejected(FilterReject::VividLazyMemoryUnavailable),
            ),
            (1, FallbackReason::None),
        ] {
            host.swap_plugin_bytes(
                "fixed",
                &build_hostile_bypass_wasm(index, u64::from(index) + 1),
            )
            .unwrap();
            let result = host.place_batch(&table, &reservations, &requests, 1, now);
            assert_eq!(result.decisions[0].worker_id, Some(2));
            assert_eq!(result.decisions[0].fallback_reason, expected);
        }
        for sample_k in [0, 1] {
            let result = place_batch_native(
                &table,
                &reservations,
                &requests,
                1,
                1,
                now,
                BuiltinPolicy::Pack,
                sample_k,
                true,
                FallbackReason::NoPluginLoaded,
            );
            assert_eq!(result.decisions[0].worker_id, Some(2));
            assert_eq!(
                result.trace.requests[0].stage_rejections.vivid_lazy_memory,
                1
            );
        }
        let counts = count_builtin_rejections(
            &table,
            &SparseCapacityOverlay::with_capacity(0),
            &requests[0],
            0,
            now,
            2,
        );
        assert_eq!(counts.vivid_lazy_memory, 1);
        assert_eq!(counts.total_rejected(), 1);
        let recorded =
            RecordedBatch::capture(1, &table, &reservations, &requests, 1, 0, now, vec![]);
        let replay = RecordedBatch::decode(&recorded.encode()).unwrap();
        let (table, _) = replay.materialize(now);
        assert!(table.host_meta[0].vivid && !table.host_meta[0].vivid_partial_restore);
        assert!(table.host_meta[1].vivid && table.host_meta[1].vivid_partial_restore);
    }

    #[test]
    fn pack_and_spread_wasm_match_native_bit_for_bit() {
        let now = Instant::now();
        let exp = now + Duration::from_secs(60);
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

        let mut table = WorkerTable::with_capacity(64);
        for i in 1..=64u64 {
            let used = ((i % 7) as u32) * 400;
            table.upsert(
                WorkerRow {
                    worker_id: i,
                    lease_term: 1,
                    shape_class: if i % 4 == 0 { 2 } else { 1 },
                    region_id: (i % 3 + 1) as u16,
                    az_id: (i % 6 + 10) as u32,
                    vpc_id: (i % 12 + 100) as u32,
                    free_cpu_millis: 4000 - used,
                    free_memory_mib: 8192 - used,
                    total_cpu_millis: 4000,
                    total_memory_mib: 8192,
                    active_jobs: (i % 7) as u32,
                    reclaimable: u8::from(i % 2 == 0),
                    draining: u8::from(i % 19 == 0),
                    ..Default::default()
                },
                meta,
            );
        }
        table.sync_soa_bytes();

        let mut reservations = ReservationTracker::new(0);
        reservations.record(3, JobId::new(0, 900), 1000, 1024);
        reservations.record(5, JobId::new(0, 901), 500, 512);

        let requests: Vec<BatchPlacementRequest> = (1..=16)
            .map(|i| {
                let tier = match i % 3 {
                    0 => JobTier::Spot,
                    1 => JobTier::OnDemand,
                    _ => JobTier::Batch,
                };
                make_req(i, tier, 500, 512, 1)
            })
            .collect();

        for (policy, host_res_fn) in [
            (
                BuiltinPolicy::Pack,
                PluginHost::with_builtin_pack
                    as fn(PluginHostConfig) -> Result<PluginHost, PluginError>,
            ),
            (BuiltinPolicy::Spread, PluginHost::with_builtin_spread),
        ] {
            for &sample_k in &[0u32, 16] {
                for &seed in &[0u64, 0xCAFE_BABE_1234_5678] {
                    // One tier per bucket (OnDemand, Spot, Batch) for exact bit-parity; mixed
                    // requests split into two Wasm buckets so OnDemand never sees spot workers.
                    for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
                        let reqs: Vec<BatchPlacementRequest> = requests
                            .iter()
                            .filter(|r| r.request.flags.tier().unwrap() == tier)
                            .cloned()
                            .collect();
                        let cfg = PluginHostConfig {
                            sample_k,
                            fallback_policy: policy,
                            ..Default::default()
                        };
                        let host = host_res_fn(cfg).expect("init host");
                        let wasm_res = host.place_batch(&table, &reservations, &reqs, seed, now);
                        let native_res = place_batch_native(
                            &table,
                            &reservations,
                            &reqs,
                            seed,
                            1,
                            now,
                            policy,
                            sample_k,
                            true,
                            FallbackReason::None,
                        );
                        assert_eq!(
                            wasm_res.decisions, native_res.decisions,
                            "mismatch for policy={policy:?} sample_k={sample_k} seed={seed} tier={tier:?}"
                        );
                        assert!(wasm_res.trace.fuel_consumed > 0);
                        assert_eq!(wasm_res.trace.fallback_count, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn hostile_infinite_loop_oom_and_filter_bypass_plugins_trap_and_fallback_cleanly() {
        let now = Instant::now();
        let exp = now + Duration::from_secs(60);
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

        let mut table = WorkerTable::with_capacity(2);
        // Worker 1 (index 0): reclaimable (MUST NOT receive OnDemand!)
        table.upsert(
            WorkerRow {
                worker_id: 1,
                lease_term: 1,
                shape_class: 1,
                free_cpu_millis: 4000,
                free_memory_mib: 8192,
                total_cpu_millis: 4000,
                total_memory_mib: 8192,
                reclaimable: 1,
                ..Default::default()
            },
            meta,
        );
        // Worker 2 (index 1): steady on-demand eligible
        table.upsert(
            WorkerRow {
                worker_id: 2,
                lease_term: 1,
                shape_class: 1,
                free_cpu_millis: 4000,
                free_memory_mib: 8192,
                total_cpu_millis: 4000,
                total_memory_mib: 8192,
                reclaimable: 0,
                ..Default::default()
            },
            meta,
        );
        table.sync_soa_bytes();

        let reservations = ReservationTracker::new(0);
        let reqs = vec![make_req(1, JobTier::OnDemand, 1000, 512, 1)];

        // 1. Infinite loop plugin -> traps with OutOfFuel, falls back cleanly to Worker 2.
        let cfg = PluginHostConfig {
            fuel_budget: 100_000,
            ..Default::default()
        };
        let host = PluginHost::with_builtin_spread(cfg).unwrap();
        host.swap_plugin_bytes("evil_loop", &build_infinite_loop_wasm())
            .unwrap();
        let res = host.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(res.decisions[0].worker_id, Some(2));
        assert_eq!(res.decisions[0].fallback_reason, FallbackReason::OutOfFuel);
        assert_eq!(res.trace.batch_fallback_reason, FallbackReason::OutOfFuel);

        // 2. OOM plugin -> refused by 4 MiB StoreLimits, falls back cleanly to Worker 2.
        host.swap_plugin_bytes("evil_oom", &build_oom_plugin_wasm())
            .unwrap();
        let res_oom = host.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(res_oom.decisions[0].worker_id, Some(2));
        assert_eq!(
            res_oom.decisions[0].fallback_reason,
            FallbackReason::MemoryLimitExceeded
        );

        // 3. Hostile filter-bypass plugin attempting to place OnDemand onto reclaimable Worker 1!
        host.swap_plugin_bytes("evil_bypass", &build_hostile_bypass_wasm(0, 1))
            .unwrap();
        let res_bypass = host.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(
            res_bypass.decisions[0].worker_id,
            Some(2),
            "host MUST reject reclaimable worker for OnDemand and re-place onto steady Worker 2"
        );
        assert_eq!(
            res_bypass.decisions[0].fallback_reason,
            FallbackReason::HostValidationRejected(FilterReject::OnDemandTierExcludesReclaimable)
        );
    }

    #[test]
    fn place_batch_short_circuits_workflow_and_places_image_build_without_wasm_fallback() {
        let now = Instant::now();
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
        let mut table = WorkerTable::with_capacity(2);
        table.upsert(
            WorkerRow {
                worker_id: 1,
                lease_term: 1,
                last_telemetry_ms: 0,
                shape_class: 1,
                az_id: 1,
                vpc_id: 1,
                reclaim_notice_ms: 0,
                free_cpu_millis: 4000,
                free_memory_mib: 8192,
                total_cpu_millis: 4000,
                total_memory_mib: 8192,
                active_jobs: 0,
                region_id: 1,
                reclaimable: 0,
                draining: 0,
            },
            meta,
        );
        table.sync_soa_bytes();

        let reservations = ReservationTracker::new(0);
        let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();

        let mut build_req = make_req(10, JobTier::OnDemand, 500, 256, 1);
        build_req.request.kind = JobKind::ImageBuild;
        let mut wf_req = make_req(12, JobTier::OnDemand, 500, 256, 1);
        wf_req.request.kind = JobKind::Workflow;
        let sandbox_req = make_req(11, JobTier::OnDemand, 500, 256, 1);

        // 1. Pure Workflow batch -> zero Wasm invocation, zero fallback_count.
        let res_only_wf = host.place_batch(&table, &reservations, &[wf_req.clone()], 0, now);
        assert_eq!(res_only_wf.decisions.len(), 1);
        assert_eq!(res_only_wf.decisions[0].worker_id, None);
        assert_eq!(
            res_only_wf.decisions[0].fallback_reason,
            FallbackReason::None
        );
        assert_eq!(res_only_wf.trace.placed_count, 0);
        assert_eq!(res_only_wf.trace.fallback_count, 0);
        assert_eq!(res_only_wf.trace.fuel_consumed, 0);
        assert_eq!(
            res_only_wf.trace.batch_fallback_reason,
            FallbackReason::None
        );

        // 2. Mixed [Workflow, ImageBuild, Sandbox] batch -> ImageBuild and Sandbox place cleanly,
        //    Workflow refused with fallback_count == 0.
        let res_mixed = host.place_batch(
            &table,
            &reservations,
            &[wf_req, build_req, sandbox_req],
            0,
            now,
        );
        assert_eq!(res_mixed.decisions.len(), 3);
        assert_eq!(res_mixed.decisions[0].worker_id, None);
        assert_eq!(res_mixed.decisions[1].worker_id, Some(1));
        assert_eq!(res_mixed.decisions[2].worker_id, Some(1));
        assert_eq!(res_mixed.trace.placed_count, 2);
        assert_eq!(res_mixed.trace.fallback_count, 0);
        assert_eq!(res_mixed.trace.batch_fallback_reason, FallbackReason::None);
    }

    #[test]
    fn mixed_model_worker_reservations_track_last_matching_card() {
        use rvisor_protocol::{GpuClass, GpuSlotClass};

        let now = Instant::now();
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
        let mut table = WorkerTable::with_capacity(2);
        table.upsert(
            WorkerRow {
                worker_id: 1,
                lease_term: 1,
                last_telemetry_ms: 0,
                shape_class: 1,
                az_id: 1,
                vpc_id: 1,
                reclaim_notice_ms: 0,
                free_cpu_millis: 8000,
                free_memory_mib: 16384,
                total_cpu_millis: 8000,
                total_memory_mib: 16384,
                active_jobs: 0,
                region_id: 1,
                reclaimable: 0,
                draining: 0,
            },
            meta,
        );
        table.set_worker_gpu_classes(
            1,
            2,
            &[
                GpuSlotClass {
                    class: GpuClass {
                        pci_device_id: 1,
                        ..Default::default()
                    },
                    model: "NVIDIA L40S".into(),
                    count: 1,
                },
                GpuSlotClass {
                    class: GpuClass {
                        pci_device_id: 2,
                        ..Default::default()
                    },
                    model: "NVIDIA H100 80GB HBM3".into(),
                    count: 1,
                },
            ],
        );
        table.sync_soa_bytes();

        let reservations = ReservationTracker::new(0);
        let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();

        let gpu_req = |seq: u64, tier: JobTier, kind: &str| {
            let mut r = make_req(seq, tier, 500, 256, 1);
            r.request.gpu_count = 1;
            r.request.gpu_kind = GpuKind::new(kind).unwrap();
            r
        };

        // 1. Same-tier batch: 1 L40S + 1 L40S + 1 H100 on a worker with 1 L40S + 1 H100.
        //    First L40S takes the last L40S; second L40S cannot place; H100 still places.
        let same_tier = host.place_batch(
            &table,
            &reservations,
            &[
                gpu_req(1, JobTier::OnDemand, "l40s"),
                gpu_req(2, JobTier::OnDemand, "l40s"),
                gpu_req(3, JobTier::OnDemand, "h100"),
            ],
            0,
            now,
        );
        assert_eq!(same_tier.decisions[0].worker_id, Some(1));
        assert_eq!(same_tier.decisions[1].worker_id, None);
        assert_eq!(same_tier.decisions[2].worker_id, Some(1));

        // 2. Mixed-tier batch (OnDemand L40S carries forward into Spot bucket):
        //    OnDemand L40S takes the last L40S; Spot L40S cannot place; Spot H100 places.
        let mixed_tier = host.place_batch(
            &table,
            &reservations,
            &[
                gpu_req(4, JobTier::OnDemand, "l40s"),
                gpu_req(5, JobTier::Spot, "l40s"),
                gpu_req(6, JobTier::Spot, "h100"),
            ],
            0,
            now,
        );
        assert_eq!(mixed_tier.decisions[0].worker_id, Some(1));
        assert_eq!(mixed_tier.decisions[1].worker_id, None);
        assert_eq!(mixed_tier.decisions[2].worker_id, Some(1));

        // 3. Prior active GPU placement on the worker (1 L40S held):
        //    a new L40S cannot place, while an H100 still places.
        table
            .gpu_jobs
            .insert(1, vec![(GpuKind::new("l40s").unwrap(), 1)]);
        let with_held = host.place_batch(
            &table,
            &reservations,
            &[
                gpu_req(7, JobTier::OnDemand, "l40s"),
                gpu_req(8, JobTier::OnDemand, "h100"),
            ],
            0,
            now,
        );
        assert_eq!(with_held.decisions[0].worker_id, None);
        assert_eq!(with_held.decisions[1].worker_id, Some(1));
    }
}
