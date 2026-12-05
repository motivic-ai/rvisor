//! Placement batch preparation, hook-chain context building, batch-tier fill, and dispatch assembly.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, JobKind, JobLimits, JobRuntime, JobTier,
    PROTOCOL_VERSION, PlacementEpoch, PlacementRecord, ProjectId, RECORD_VERSION, WorkerId,
};

use crate::batch::FleetRoom;
use crate::bursting::{
    DEFAULT_DISK_MIB, EqPeakHoldEstimator, JobPlacementConstraints, MIN_RAM_MIB, MIN_VCPUS_MILLIS,
    WorkerCapacityLedger, WorkerHardwareProfile,
};
use crate::hook_chain::{BurstPlacementContext, HookChainHandle};
use crate::plugin::{BatchPlacementRequest, PluginHost};

#[cfg(test)]
use super::super::SLOW_RENEWAL_PATH;
use super::super::config::{RefusalKind, SpawnBuildError, validate_create_request_for_placement};
use super::super::{
    BATCH_FILL_BACKOFF, MAX_SPAWN_BATCH_ITEMS, build_spawn_item, unix_ms, unix_now_ms,
};
use super::SchedulerState;
#[cfg(test)]
use super::types::PlacementEvent;
use super::types::{
    ActivePlacement, CandidateJob, DispatchItem, ExclusionKind, JobPhase, TrackedJob,
};

impl SchedulerState {
    /// Returns `true` when `job_id`'s target region is configured in
    /// [`Self::blackout_coordinator`] and currently cordoned (`Degraded`, `Blackout`, or
    /// `Recovering`).
    pub(in crate::scheduler) fn is_job_region_cordoned(&self, job_id: JobId) -> bool {
        let Some(ref coord) = self.blackout_coordinator else {
            return false;
        };
        let region_id = if job_id.region_id() != 0 {
            Some(u16::from(job_id.region_id()))
        } else {
            self.local_region
                .as_deref()
                .and_then(|name| coord.region_id_by_name(name))
        };
        let Some(rid) = region_id else {
            return false;
        };
        coord.region_name(rid).is_some() && !coord.is_admitting_new_placements(rid)
    }

    /// Returns `true` when [`Self::billing`] is configured and refuses new placement for
    /// `tenant_id` (`quota_exhausted`), using the non-blocking in-memory cache so the
    /// global `SchedulerState` lock is never held across backend RPCs.
    pub(in crate::scheduler) fn is_tenant_quota_denied(&self, tenant_id: ProjectId) -> bool {
        self.billing
            .as_ref()
            .is_some_and(|billing| billing.check_admission_cached(tenant_id).is_err())
    }

    fn build_hook_chain_context(&self, cand: &CandidateJob) -> BurstPlacementContext {
        let region_name = self
            .blackout_coordinator
            .as_ref()
            .and_then(|c| c.region_name(u16::from(cand.job_id.region_id())))
            .or(self.local_region.as_deref())
            .unwrap_or("default")
            .to_owned();

        let default_arch = self
            .workers
            .values()
            .next()
            .map_or(rvisor_protocol::HostArch::X86_64, |w| w.probe.arch);
        let cpu_req = cand.request.cpu_millis.max(MIN_VCPUS_MILLIS);
        let mem_req = u64::from(cand.request.memory_mib).max(MIN_RAM_MIB);
        let req_gpu_kind = (!cand.request.gpu_kind.as_str().is_empty())
            .then(|| cand.request.gpu_kind.as_str().to_owned());
        let constraints = JobPlacementConstraints {
            tier: cand.request.flags.tier().unwrap_or(JobTier::OnDemand),
            runtime: cand.request.runtime,
            vcpus_requested_millis: cpu_req,
            vcpus_limit_millis: cpu_req,
            ram_requested_mib: mem_req,
            ram_limit_mib: mem_req,
            disk_mib: DEFAULT_DISK_MIB,
            arch: default_arch,
            cpu_caps: 0,
            min_cpu_perf_score: 0.0,
            gpu_kind: req_gpu_kind.clone(),
            gpu_count: cand.request.gpu_count,
            gpu_exact_class: cand.gpu_exact_class.clone(),
            region: region_name.clone(),
            sensitive: false,
        };

        let mut ledgers = Vec::with_capacity(self.workers.len());
        for (&worker_id, entry) in &self.workers {
            if cand.batch_req.excluded_workers.contains(&worker_id) {
                continue;
            }
            let idx = self.worker_table.index_of(worker_id);
            let reserved = self.reservations.totals_for(worker_id);
            let free_cpu = idx
                .map_or(entry.probe.total_cpu_millis, |i| {
                    self.worker_table.free_cpu_millis[i]
                })
                .saturating_sub(reserved.cpu_millis);
            let free_mem = idx
                .map_or(entry.probe.total_memory_mib, |i| {
                    self.worker_table.free_memory_mib[i]
                })
                .saturating_sub(reserved.memory_mib);
            let free_gpus = idx.map_or(0, |i| {
                self.worker_table.free_gpus(i, cand.request.gpu_kind, &[])
            });
            let worker_gpu_kind = match (&req_gpu_kind, free_gpus > 0) {
                (Some(kind), true) => Some(kind.clone()),
                _ => entry.probe.gpu_classes.first().map(|c| c.model.clone()),
            };
            let row_draining = idx.is_some_and(|i| {
                (self.worker_table.region_flags[i] & crate::table::REGION_FLAG_DRAINING) != 0
            });
            let worker_region = self
                .blackout_coordinator
                .as_ref()
                .and_then(|c| c.region_name(entry.locality.region_id))
                .map(str::to_owned)
                .unwrap_or_else(|| region_name.clone());
            let profile = WorkerHardwareProfile {
                vivid: entry.probe.vivid,
                vivid_partial_restore: entry.probe.vivid_partial_restore,
                worker_id,
                arch: entry.probe.arch,
                cpu_caps: 0,
                cpu_perf_score: 1.0,
                gpu_kind: worker_gpu_kind,
                gpu_total: free_gpus,
                region: worker_region,
                reclaimable: entry.probe.reclaimable,
                draining: entry.draining || row_draining,
                sensitive_numa_isolated: false,
                allocatable_cpu_millis: free_cpu,
                allocatable_memory_mib: u64::from(free_mem),
                allocatable_disk_mib: DEFAULT_DISK_MIB * 4,
            };
            ledgers.push(WorkerCapacityLedger::new(profile));
        }

        BurstPlacementContext {
            job_id: cand.job_id,
            constraints,
            workers: ledgers,
            estimator: Arc::new(EqPeakHoldEstimator::default()),
            now_unix_ms: unix_now_ms(),
            rng_seed: self.placement_seed,
        }
    }

    pub(in crate::scheduler) fn candidate(
        &self,
        job_id: JobId,
        job: &TrackedJob,
        now: Instant,
    ) -> Option<CandidateJob> {
        let mut excluded: Vec<WorkerId> = job
            .excluded_workers
            .iter()
            .filter_map(|(&wid, entry)| entry.is_active(now).then_some(wid))
            .collect();
        // A worker whose session predates `SpawnSource::Bare` cannot be sent one.
        if job.request.kind != JobKind::ImageBuild && job.request.runtime == JobRuntime::Bare {
            excluded.extend(
                self.workers
                    .values()
                    .filter(|w| w.outbound.protocol_version() < PROTOCOL_VERSION)
                    .map(|w| w.worker_id),
            );
        }
        // Exact GPU class enforcement for GPU snapshot restore/resume (#1778):
        // default-on unless the request explicitly opted into cross-driver resume.
        if job.request.gpu_count > 0
            && let Some(ref exact_class) = job.gpu_exact_class
        {
            let req = crate::GpuClassRequirement::exact(exact_class.clone(), job.request.gpu_count);
            excluded.extend(
                self.workers
                    .values()
                    .filter(|w| !req.matches_probe(&w.probe))
                    .map(|w| w.worker_id),
            );
        }
        // D11 Vivid snapshot restore compatibility (#2156): require workers advertising
        // the snapshot's baked `cpu_tag` or (fail-closed backstop) exact `machine_view_digest`.
        if job.request.runtime == JobRuntime::Vivid
            && let Some(ref view) = job.vivid_snapshot_view
        {
            let required_digest =
                (view.machine_view_digest != [0; 32]).then_some(view.machine_view_digest);
            excluded.extend(
                self.workers
                    .values()
                    .filter(|w| {
                        crate::stages::check_vivid_view_compat(
                            JobRuntime::Vivid,
                            &w.probe.vivid_cpu_tags,
                            w.probe.vivid_machine_view_digest,
                            view.cpu_tag.as_deref(),
                            required_digest,
                        )
                        .is_err()
                    })
                    .map(|w| w.worker_id),
            );
        }
        CandidateJob::new(job_id, job, excluded)
    }

    pub(in crate::scheduler) fn promote_due_batch_jobs(&mut self, now: Instant) {
        while let Some((at, job_id)) = self.batch_backlog.pop_due(now) {
            if let Some(job) = self.jobs.get_mut(&job_id)
                && job.phase == JobPhase::Pending
                && job.batch_promote_at == Some(at)
            {
                job.batch_promote_at = None;
                self.pending_queue.push_back(job_id);
            }
        }
    }

    pub(in crate::scheduler) fn batch_fill_due(&self, now: Instant) -> bool {
        !self.batch_backlog.is_empty() && self.batch_fill_after.is_none_or(|at| now >= at)
    }

    /// One window of waiting batch jobs, cut to this shard's share of the fleet's room above
    /// [`crate::BATCH_FLEET_HEADROOM_PERCENT`].
    pub(in crate::scheduler) fn batch_fill_candidates(
        &mut self,
        membership_shards: u16,
        now: Instant,
    ) -> Vec<CandidateJob> {
        let mut room = FleetRoom::measure(
            &self.worker_table,
            &self.reservations,
            self.batch_room_shards.max(membership_shards),
        );
        if room == FleetRoom::default() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (at, job_id) in self.batch_backlog.window(MAX_SPAWN_BATCH_ITEMS) {
            if self.exits_in_flight.contains(&job_id) || self.is_job_region_cordoned(job_id) {
                continue;
            }
            let Some(job) = self.jobs.get(&job_id) else {
                self.batch_backlog.remove(at, job_id);
                continue;
            };
            if job.phase != JobPhase::Pending || job.exiting || job.batch_promote_at != Some(at) {
                self.batch_backlog.remove(at, job_id);
                continue;
            }
            if job.retry_after.is_some_and(|r| now < r) {
                continue;
            }
            if self.is_tenant_quota_denied(job.request.tenant_id) {
                continue;
            }
            let Some(cand) = self.candidate(job_id, job, now) else {
                continue;
            };
            if room.take(job.request.cpu_millis, job.request.memory_mib) {
                out.push(cand);
            }
        }
        out
    }

    /// Walk `pending_queue` once in bounded Wasm batches (`<= MAX_SPAWN_BATCH_ITEMS`),
    /// run the active WebAssembly plugin (with Repo Rule 6 built-in stage validation &
    /// deterministic fallback), record watermarked shard reservations, and prepare dispatches.
    /// Batch jobs due at `now` join the queue first; when nothing else is left waiting, one
    /// window of waiting batch jobs is offered within the fleet's room.
    ///
    /// Returns `(dispatches, earliest_retry_after, timed_out_exits)`. Jobs waiting for workers or
    /// in backoff stay in `pending_queue` without head-of-line blocking later jobs.
    pub(in crate::scheduler) fn prepare_dispatches(
        &mut self,
        plugin_host: &PluginHost,
        placement_hook_chain: Option<&HookChainHandle<BurstPlacementContext, Option<WorkerId>>>,
        hook_chain_evals: &AtomicU64,
        unsupported_kind_refusals: &AtomicU64,
        membership_shards: u16,
        now: Instant,
    ) -> (
        Vec<DispatchItem>,
        Option<Instant>,
        Vec<(ExitRecord, String)>,
    ) {
        #[cfg(test)]
        if let Some(events) = &self.placement_events {
            let _ = events.send(PlacementEvent::Pass);
        }
        #[cfg(test)]
        if let Some(pause) = self.pause_dispatches.take() {
            let _ = pause.recv_timeout(SLOW_RENEWAL_PATH);
        }
        self.promote_due_batch_jobs(now);
        let queue_len = self.pending_queue.len();
        if (queue_len == 0 && self.batch_backlog.is_empty()) || self.workers.is_empty() {
            return (Vec::new(), None, Vec::new());
        }

        let mut ready_jobs: Vec<CandidateJob> = Vec::with_capacity(queue_len);
        let mut earliest_retry: Option<Instant> = None;
        let mut timed_out_exits: Vec<(ExitRecord, String)> = Vec::new();
        let all_excluded_timeout = Duration::from_millis(self.all_excluded_timeout_ms);

        for _ in 0..queue_len {
            let Some(job_id) = self.pending_queue.pop_front() else {
                break;
            };
            if self.exits_in_flight.contains(&job_id) {
                self.pending_queue.push_back(job_id);
                continue;
            }
            let Some(job) = self
                .jobs
                .get(&job_id)
                .filter(|j| j.phase == JobPhase::Pending && !j.exiting)
            else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };
            let (req_validation, retry_after) = (
                validate_create_request_for_placement(&job.request),
                job.retry_after,
            );

            // Defense-in-depth exhaustive JobKind + create-request check before batch placement.
            if let Err(err) = req_validation {
                let create_log_index = self.jobs.remove(&job_id).map_or(0, |j| j.create_log_index);
                let refusal = RefusalKind::from_spawn_error(err);
                if self.record_refused_job(job_id, create_log_index, refusal) {
                    let count = if matches!(err, SpawnBuildError::UnsupportedJobKind(_)) {
                        unsupported_kind_refusals
                            .fetch_add(1, Ordering::Relaxed)
                            .saturating_add(1)
                    } else {
                        unsupported_kind_refusals.load(Ordering::Relaxed)
                    };
                    self.diagnostics.send(format!(
                        "rvisor-infra-scheduler: refusing job {} in placement queue: {err} (total_unsupported_kind_refusals={count})",
                        job_id
                    ));
                }
                continue;
            }

            // Check expiring worker exclusions and bounded all-workers-excluded wait (`Issue #521`).
            let has_unexcluded_worker = self
                .workers
                .keys()
                .any(|wid| !job.excluded_workers.contains_key(wid));
            let all_live_excluded = self.workers.keys().all(|wid| {
                job.excluded_workers
                    .get(wid)
                    .is_some_and(|e| e.is_active(now))
            });
            let earliest_excl_expiry = self
                .workers
                .keys()
                .filter_map(|wid| job.excluded_workers.get(wid))
                .filter_map(|e| e.expires_at.filter(|&exp| now < exp))
                .min();

            let timed_out_exit = {
                let job = self.jobs.get_mut(&job_id).expect("checked above");
                if has_unexcluded_worker {
                    job.all_excluded_since = None;
                } else if all_live_excluded {
                    job.all_excluded_since.get_or_insert(now);
                }
                if let Some(since) = job.all_excluded_since {
                    let deadline = since + all_excluded_timeout;
                    if now >= deadline {
                        if let Some((wid, attempt, epoch)) = job.last_committed_placement {
                            job.exiting = true;
                            job.queued = false;
                            Some((
                                ExitRecord {
                                    record_version: RECORD_VERSION,
                                    job_id,
                                    reason: ExitReason::Failed,
                                    worker_id: wid,
                                    epoch,
                                    attempt,
                                    exit_code: -1,
                                    exited_at_unix_ms: unix_ms(),
                                    cpu_usec_total: 0,
                                    mem_byte_ms_total: 0,
                                },
                                format!(
                                    "all live workers remained excluded for {}ms",
                                    self.all_excluded_timeout_ms
                                ),
                            ))
                        } else {
                            None
                        }
                    } else {
                        earliest_retry = Some(earliest_retry.map_or(deadline, |e| e.min(deadline)));
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(exit_pair) = timed_out_exit {
                timed_out_exits.push(exit_pair);
                continue;
            }
            if all_live_excluded {
                if let Some(exp) = earliest_excl_expiry {
                    earliest_retry = Some(earliest_retry.map_or(exp, |e| e.min(exp)));
                }
                self.pending_queue.push_back(job_id);
                continue;
            }

            if let Some(retry_at) = retry_after
                && now < retry_at
            {
                earliest_retry = Some(earliest_retry.map_or(retry_at, |e| e.min(retry_at)));
                self.pending_queue.push_back(job_id);
                continue;
            }

            if self.is_job_region_cordoned(job_id) {
                self.pending_queue.push_back(job_id);
                continue;
            }

            let tenant_id = self
                .jobs
                .get(&job_id)
                .expect("checked above")
                .request
                .tenant_id;
            if self.is_tenant_quota_denied(tenant_id) {
                self.pending_queue.push_back(job_id);
                continue;
            }

            let job = self.jobs.get(&job_id).expect("checked above");
            // Refuse to wrap or saturate Attempt / PlacementEpoch counters.
            let Some(cand) = self.candidate(job_id, job, now) else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };
            ready_jobs.push(cand);
        }

        if ready_jobs.is_empty() && !self.batch_fill_due(now) {
            return (Vec::new(), earliest_retry, timed_out_exits);
        }

        self.worker_table.refresh_host_eligibility(now);
        self.worker_table.sync_soa_bytes();

        let mut dispatches = Vec::new();
        let refreshed_gpus = self.refresh_gpu_jobs(&ready_jobs);
        for chunk in ready_jobs.chunks(MAX_SPAWN_BATCH_ITEMS) {
            self.place_candidates(
                chunk,
                plugin_host,
                placement_hook_chain,
                hook_chain_evals,
                unsupported_kind_refusals,
                now,
                &mut dispatches,
            );
        }
        // Batch fill runs after the ordinary pass has offered every ready job, and only when that
        // pass dispatched nothing, so it takes nothing a waiting job could have used this pass.
        if dispatches.is_empty() && self.batch_fill_due(now) {
            let fill = self.batch_fill_candidates(membership_shards, now);
            if !refreshed_gpus {
                self.refresh_gpu_jobs(&fill);
            }
            self.place_candidates(
                &fill,
                plugin_host,
                placement_hook_chain,
                hook_chain_evals,
                unsupported_kind_refusals,
                now,
                &mut dispatches,
            );
            if dispatches.is_empty() {
                self.batch_fill_after = Some(now + BATCH_FILL_BACKOFF);
            } else {
                self.batch_fill_after = None;
                self.batch_backlog.rewind();
            }
        }

        (dispatches, earliest_retry, timed_out_exits)
    }

    pub(in crate::scheduler) fn refresh_gpu_jobs(&mut self, candidates: &[CandidateJob]) -> bool {
        if !candidates.iter().any(|c| c.request.gpu_count > 0) {
            return false;
        }
        self.worker_table.gpu_jobs.clear();
        for job in self.jobs.values() {
            if job.request.gpu_count > 0
                && let Some(active) = &job.active_placement
            {
                self.worker_table
                    .gpu_jobs
                    .entry(active.worker_id)
                    .or_default()
                    .push((job.request.gpu_kind, job.request.gpu_count));
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::scheduler) fn place_candidates(
        &mut self,
        chunk: &[CandidateJob],
        plugin_host: &PluginHost,
        placement_hook_chain: Option<&HookChainHandle<BurstPlacementContext, Option<WorkerId>>>,
        hook_chain_evals: &AtomicU64,
        unsupported_kind_refusals: &AtomicU64,
        now: Instant,
        dispatches: &mut Vec<DispatchItem>,
    ) {
        if chunk.is_empty() {
            return;
        }
        let leader_term = self.leader_term;
        let chosen_workers: Vec<Option<WorkerId>> = if placement_hook_chain.is_some() {
            Vec::new()
        } else {
            let batch_reqs: Vec<BatchPlacementRequest> =
                chunk.iter().map(|c| c.batch_req.clone()).collect();
            let result = plugin_host.place_batch(
                &self.worker_table,
                &self.reservations,
                &batch_reqs,
                self.placement_seed,
                now,
            );
            result.decisions.into_iter().map(|d| d.worker_id).collect()
        };

        for (idx, cand) in chunk.iter().enumerate() {
            let chosen_worker_id = if let Some(chain) = placement_hook_chain {
                let ctx = self.build_hook_chain_context(cand);
                let outcome = chain.evaluate(&ctx);
                hook_chain_evals.fetch_add(1, Ordering::Relaxed);
                outcome.action
            } else {
                chosen_workers[idx]
            };
            let target = chosen_worker_id.and_then(|worker_id| {
                let worker = self.workers.get(&worker_id)?;
                // Membership can advertise a replacement before its spawn session connects.
                if crate::stages::check_runtime(
                    cand.request.runtime,
                    worker.probe.vivid,
                    worker.probe.vivid_partial_restore,
                )
                .is_err()
                {
                    self.exclude_worker_for_job(
                        cand.job_id,
                        worker_id,
                        ExclusionKind::Transient,
                        now,
                    );
                    return None;
                }
                if cand.request.runtime == JobRuntime::Vivid
                    && let Some(ref view) = cand.vivid_snapshot_view
                {
                    let required_digest =
                        (view.machine_view_digest != [0; 32]).then_some(view.machine_view_digest);
                    if crate::stages::check_vivid_view_compat(
                        JobRuntime::Vivid,
                        &worker.probe.vivid_cpu_tags,
                        worker.probe.vivid_machine_view_digest,
                        view.cpu_tag.as_deref(),
                        required_digest,
                    )
                    .is_err()
                    {
                        self.exclude_worker_for_job(
                            cand.job_id,
                            worker_id,
                            ExclusionKind::InvalidSpec,
                            now,
                        );
                        return None;
                    }
                }
                if cand.request.gpu_count > 0
                    && let Some(ref exact_class) = cand.gpu_exact_class
                {
                    let req = crate::GpuClassRequirement::exact(
                        exact_class.clone(),
                        cand.request.gpu_count,
                    );
                    if !req.matches_probe(&worker.probe) {
                        self.exclude_worker_for_job(
                            cand.job_id,
                            worker_id,
                            ExclusionKind::InvalidSpec,
                            now,
                        );
                        return None;
                    }
                }
                Some((worker_id, worker.lease_term, Arc::clone(&worker.outbound)))
            });
            let Some((worker_id, lease_term, outbound)) = target else {
                // Keep in queue for future worker joins or capacity releases without
                // stalling later items (e.g., Spot jobs behind a waiting on-demand job).
                // A waiting batch job stays in the backlog instead.
                if self
                    .jobs
                    .get(&cand.job_id)
                    .is_some_and(|j| j.batch_promote_at.is_none())
                {
                    self.pending_queue.push_back(cand.job_id);
                }
                continue;
            };

            let attempt = Attempt(cand.next_attempt);
            let epoch = cand.next_epoch;
            // Construct and validate SpawnItem BEFORE recording any worker reservation
            // or mutating job state so unsupported/invalid requests never reserve capacity.
            let mut spawn_item = match build_spawn_item(cand.job_id, &cand.request, attempt, epoch)
            {
                Ok(item) => item,
                Err(err) => {
                    let create_log_index = self
                        .jobs
                        .remove(&cand.job_id)
                        .map_or(0, |j| j.create_log_index);
                    let refusal = RefusalKind::from_spawn_error(err);
                    if self.record_refused_job(cand.job_id, create_log_index, refusal) {
                        let count = if matches!(err, SpawnBuildError::UnsupportedJobKind(_)) {
                            unsupported_kind_refusals
                                .fetch_add(1, Ordering::Relaxed)
                                .saturating_add(1)
                        } else {
                            unsupported_kind_refusals.load(Ordering::Relaxed)
                        };
                        self.diagnostics.send(format!(
                            "rvisor-infra-scheduler: refusing job {} in dispatch build: {err} (total_unsupported_kind_refusals={count})",
                            cand.job_id
                        ));
                    }
                    continue;
                }
            };
            if spawn_item.runtime == JobRuntime::Vivid
                && let Some(ref view) = cand.vivid_snapshot_view
            {
                spawn_item.vivid_cpu_tag = view.cpu_tag.clone();
            }

            let limits = JobLimits {
                cpu_millis: cand.request.cpu_millis,
                memory_mib: cand.request.memory_mib,
            };
            if cand.request.gpu_count > 0 {
                self.worker_table
                    .gpu_jobs
                    .entry(worker_id)
                    .or_default()
                    .push((cand.request.gpu_kind, cand.request.gpu_count));
            }
            let res_seq = self.reservations.record(
                worker_id,
                cand.job_id,
                limits.cpu_millis,
                limits.memory_mib,
            );

            let job = self.jobs.get_mut(&cand.job_id).expect("tracked job exists");
            if let Some(at) = job.batch_promote_at {
                self.batch_backlog.remove(at, cand.job_id);
            }
            job.next_attempt = cand.following_attempt;
            job.next_epoch = PlacementEpoch(cand.following_epoch);
            job.queued = false;
            job.retry_after = None;
            job.phase = JobPhase::Placed;
            job.active_placement = Some(ActivePlacement {
                worker_id,
                lease_term,
                leader_term,
                attempt,
                epoch,
                reserved: true,
                reservation_seq: Some(res_seq),
                committing: true,
                admitted: false,
                ready: false,
                control_endpoint: None,
            });

            let placement_record = PlacementRecord::assigned(
                cand.job_id,
                worker_id,
                attempt,
                epoch,
                // Keep the unset marker for an invalid id from outside log admission.
                cand.job_id.private_network_id().unwrap_or(0),
                0,
                unix_now_ms(),
            );

            dispatches.push(DispatchItem {
                job_id: cand.job_id,
                worker_id,
                lease_term,
                leader_term,
                outbound,
                placement_record,
                spawn_item,
            });
        }
    }
}
