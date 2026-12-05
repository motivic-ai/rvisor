//! Per-store resource limiting, pre-instantiated Wasm plugin instances, and Wasm bucket execution.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rvisor_protocol::{JobCreateRequest, JobTier, WorkerId};
use wasmtime::{
    Instance, Memory, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, Trap, TypedFunc,
};

use crate::filter::{AffinityTier, classify_affinity};
use crate::plugin::abi::{
    ABI_EXCLUSION_LEN, ABI_OUT_LEN, ABI_REQUEST_LEN, ABI_RESERVATION_LEN, ABI_TRACE_LEN,
    AbiExclusion, AbiPlaceOut, AbiPlaceRequest, AbiPlaceTrace, AbiReservation, BatchMemoryLayout,
    MAX_PLUGIN_MEMORY_BYTES, NO_WORKER_IDX, PLACE_HEADER_LEN, PLACE_HEADER_OFFSET,
    REQ_FLAG_IS_RESUME, REQ_FLAG_IS_SPOT, REQ_FLAG_REGION_PINNED,
};
use crate::plugin::replay::{BatchPlacementRequest, PlacementDecision};
use crate::plugin::trace::{
    BatchDecisionTrace, DECISION_TRACE_SCHEMA_VERSION, FallbackReason, RequestDecisionTrace,
    StageRejectionCounts,
};
use crate::reservations::ReservationTracker;
use crate::stages::{StageContext, run_builtin_stages};
use crate::table::{REGION_FLAG_HOST_ELIGIBLE, REGION_FLAG_RECLAIMABLE, WorkerTable};

use super::compile::CompiledPlugin;
use super::overlay::{
    SparseCapacityOverlay, count_builtin_rejections, place_batch_native_with_extra,
    place_single_native,
};
use super::{
    ActivePluginSlot, BatchPlacementResult, MAX_DIAGNOSTIC_SCAN_WORKERS, MAX_PLUGIN_TABLE_ELEMENTS,
    PluginError, PluginHostConfig, resolve_request_sticky,
};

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

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_single_wasm_bucket(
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
                            vivid_machine_view_digest: table.worker_vivid_view_digest_at(wi),
                            vivid_cpu_tags: table.worker_vivid_cpu_tags_at(wi),
                            required_vivid_cpu_tag: None,
                            required_vivid_machine_view_digest: None,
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
