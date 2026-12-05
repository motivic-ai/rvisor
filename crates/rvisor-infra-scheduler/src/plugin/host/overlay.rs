//! Pure-Rust native batch placer and sparse intra-batch capacity overlay.

use std::collections::HashMap;
use std::time::Instant;

use rvisor_protocol::{GpuKind, JobCreateRequest, JobTier, WorkerId};

use crate::filter::{AffinityTier, BuiltinPolicy, classify_affinity, compute_placement_score};
use crate::plugin::replay::{BatchPlacementRequest, PlacementDecision};
use crate::plugin::trace::{
    BatchDecisionTrace, DECISION_TRACE_SCHEMA_VERSION, FallbackReason, RequestDecisionTrace,
    StageRejectionCounts,
};
use crate::reservations::ReservationTracker;
use crate::stages::{StageContext, run_builtin_stages};
use crate::table::WorkerTable;

use super::{BatchPlacementResult, resolve_request_sticky};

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
pub(super) struct SparseCapacityOverlay {
    gpu_jobs: HashMap<usize, Vec<(GpuKind, u16)>>,
    deltas: HashMap<usize, (u32, u32, u32)>,
}

impl SparseCapacityOverlay {
    pub(super) fn with_capacity(cap: usize) -> Self {
        Self {
            deltas: HashMap::with_capacity(cap),
            gpu_jobs: HashMap::new(),
        }
    }

    pub(super) fn spend_job(&mut self, wi: usize, req: &JobCreateRequest) {
        self.spend(wi, req.cpu_millis, req.memory_mib, 1);
        self.spend_gpus(wi, req);
    }

    pub(super) fn spend_gpus(&mut self, wi: usize, req: &JobCreateRequest) {
        if req.gpu_count > 0 {
            self.gpu_jobs
                .entry(wi)
                .or_default()
                .push((req.gpu_kind, req.gpu_count));
        }
    }

    pub(super) fn free_gpus(&self, table: &WorkerTable, wi: usize, req: &JobCreateRequest) -> u16 {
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
    pub(super) fn spend(&mut self, wi: usize, cpu: u32, mem: u32, jobs: u32) {
        let entry = self.deltas.entry(wi).or_insert((0, 0, 0));
        entry.0 = entry.0.saturating_add(cpu);
        entry.1 = entry.1.saturating_add(mem);
        entry.2 = entry.2.saturating_add(jobs);
    }

    #[inline]
    pub(super) fn effective(&self, table: &WorkerTable, wi: usize) -> (u32, u32, u32) {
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
pub(super) fn place_batch_native_with_extra(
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
pub(super) fn place_single_native(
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

pub(super) fn count_builtin_rejections(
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
            vivid_machine_view_digest: table.worker_vivid_view_digest_at(wi),
            vivid_cpu_tags: table.worker_vivid_cpu_tags_at(wi),
            required_vivid_cpu_tag: None,
            required_vivid_machine_view_digest: None,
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
