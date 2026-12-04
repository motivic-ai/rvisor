//! Single-threaded discrete-event simulation engine driving `AutoscalerCore`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::sync::Arc;

use rvisor_protocol::{HostArch, JobTier};

use super::cloud_sim::DesCloudDriver;
use super::rng::{SplitMix64, StateHasher};
use super::scenario::{SimCloudProfile, TraceEvent, TraceEventKind, WorkloadScenario};
use super::scorecard::DesScorecard;
use crate::fleet_cloud::{
    CapacityType, CloudError, CloudInstance, ManualClock, ProviderInstanceState,
};
use crate::fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, AutoscalerFleetError, AutoscalerTickReport, DemandBucket,
    FleetDemandSnapshot, LeaseToken, TrackedWorker,
};
use crate::state_machine::{
    DrainReason, JobLifecycleState, RegionLifecycleState, WorkerLifecycleState,
};

const MS_PER_HOUR: u64 = 3_600_000;

#[derive(Clone, Debug, Eq, PartialEq)]
struct DesEvent {
    at_ms: u64,
    seq: u64,
    kind: DesEventKind,
}

impl Ord for DesEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        self.at_ms
            .cmp(&other.at_ms)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for DesEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DesEventKind {
    AutoscalerTick,
    Trace(TraceEventKind),
    WorkerStateAdvance {
        instance_id: String,
        next_state: WorkerLifecycleState,
    },
    JobComplete {
        job_id: u64,
        attempt: u32,
    },
    JobQueueTimeout {
        job_id: u64,
    },
    SpotTerminate {
        instance_id: String,
    },
    StockoutEnd {
        machine_type: String,
        capacity_type: CapacityType,
        availability_zone: Option<String>,
    },
    RegionBlackoutEnd {
        region: String,
    },
}

#[derive(Clone, Debug)]
struct SimJob {
    tier: JobTier,
    arch: HostArch,
    vcpus_millis: u64,
    ram_mib: u64,
    remaining_duration_ms: u64,
    arrived_at_ms: u64,
    started_at_ms: Option<u64>,
    last_started_at_ms: Option<u64>,
    placement_attempt: u32,
    sensitive: bool,
    lifecycle: JobLifecycleState,
    assigned_worker: Option<String>,
    slo_breached: bool,
}

#[derive(Clone, Debug)]
struct SimWorkerRuntime {
    machine_type: String,
    arch: HostArch,
    capacity_type: CapacityType,
    availability_zone: String,
    total_cpu_millis: u64,
    total_ram_mib: u64,
    used_cpu_millis: u64,
    used_ram_mib: u64,
    hourly_cost_micros: u64,
    running_jobs: Vec<u64>,
    live_for_billing: bool,
    active_for_util: bool,
}

const fn arch_rank(arch: HostArch) -> u8 {
    match arch {
        HostArch::Arm64 => 0,
        HostArch::X86_64 => 1,
    }
}

/// Pure, single-threaded, seed-driven discrete-event simulator over [`AutoscalerCore`].
pub struct DesSimulator {
    profile: SimCloudProfile,
    clock: Arc<ManualClock>,
    driver: DesCloudDriver,
    core: AutoscalerCore<DesCloudDriver, Arc<ManualClock>>,
    rng: SplitMix64,
    hasher: StateHasher,
    queue: BinaryHeap<Reverse<DesEvent>>,
    next_event_seq: u64,
    next_job_id: u64,
    region_state: RegionLifecycleState,

    // Runtime state mirrored for fast O(1) accounting and placement.
    workers: BTreeMap<String, SimWorkerRuntime>,
    jobs: BTreeMap<u64, SimJob>,
    pending_queue: VecDeque<u64>,
    cheapest_class_by_arch: BTreeMap<u8, String>,

    // Time-weighted accounting integrators.
    last_accounting_ms: u64,
    total_instance_ms: u128,
    total_cost_micro_ms: u128,
    total_active_cpu_ms: u128,
    total_used_cpu_ms: u128,

    // Scorecard counters.
    total_jobs: u64,
    admitted_jobs: u64,
    rejected_or_timed_out_jobs: u64,
    on_demand_slo_breaches: u64,
    spot_reclaims: u64,
    stockout_events: u64,
    peak_workers: u32,
    scale_up_actions: u64,
    scale_down_actions: u64,
    fallback_class_launches: u64,
    total_events_processed: u64,
    wait_samples_ms: Vec<u64>,
}

impl DesSimulator {
    /// Construct a new deterministic simulator driving `AutoscalerCore` with `config` and `seed`.
    pub fn new(profile: SimCloudProfile, config: AutoscalerCoreConfig, seed: u64) -> Self {
        let clock = Arc::new(ManualClock::new(0));
        let driver = DesCloudDriver::new(&profile, Arc::clone(&clock));
        let core = AutoscalerCore::new(driver.clone(), Arc::clone(&clock), config);

        let mut cheapest_class_by_arch: BTreeMap<u8, (u64, String)> = BTreeMap::new();
        for class in &profile.classes {
            let entry = &class.catalog_entry;
            let key = arch_rank(entry.arch());
            let replace = match cheapest_class_by_arch.get(&key) {
                None => true,
                Some((cost, name)) => {
                    entry.hourly_cost_micros < *cost
                        || (entry.hourly_cost_micros == *cost
                            && entry.machine_type() < name.as_str())
                }
            };
            if replace {
                cheapest_class_by_arch.insert(
                    key,
                    (entry.hourly_cost_micros, entry.machine_type().to_owned()),
                );
            }
        }
        let cheapest_class_by_arch = cheapest_class_by_arch
            .into_iter()
            .map(|(arch, (_, mt))| (arch, mt))
            .collect();

        Self {
            profile,
            clock,
            driver,
            core,
            rng: SplitMix64::new(seed),
            hasher: StateHasher::new(seed),
            queue: BinaryHeap::new(),
            next_event_seq: 1,
            next_job_id: 1,
            region_state: RegionLifecycleState::Active,
            workers: BTreeMap::new(),
            jobs: BTreeMap::new(),
            pending_queue: VecDeque::new(),
            cheapest_class_by_arch,
            last_accounting_ms: 0,
            total_instance_ms: 0,
            total_cost_micro_ms: 0,
            total_active_cpu_ms: 0,
            total_used_cpu_ms: 0,
            total_jobs: 0,
            admitted_jobs: 0,
            rejected_or_timed_out_jobs: 0,
            on_demand_slo_breaches: 0,
            spot_reclaims: 0,
            stockout_events: 0,
            peak_workers: 0,
            scale_up_actions: 0,
            scale_down_actions: 0,
            fallback_class_launches: 0,
            total_events_processed: 0,
            wait_samples_ms: Vec::new(),
        }
    }

    /// Read-only view of all tracked workers inside the underlying [`AutoscalerCore`].
    pub fn tracked_workers(&self) -> &BTreeMap<String, TrackedWorker> {
        self.core.workers()
    }

    /// Run a [`WorkloadScenario`] to completion and return its [`DesScorecard`].
    pub fn run_scenario(
        scenario: &WorkloadScenario,
        config: AutoscalerCoreConfig,
        seed: u64,
    ) -> DesScorecard {
        let mut sim = Self::new(scenario.profile.clone(), config, seed);
        sim.run(&scenario.events, scenario.horizon_ms)
    }

    /// Execute `trace` up to `horizon_ms` and return the deterministic [`DesScorecard`].
    pub fn run(&mut self, trace: &[TraceEvent], horizon_ms: u64) -> DesScorecard {
        self.seed_initial_fleet();

        // Schedule all trace events within horizon.
        for ev in trace {
            if ev.at_ms <= horizon_ms {
                self.push_event(ev.at_ms, DesEventKind::Trace(ev.kind.clone()));
            }
        }

        // Schedule first autoscaler tick.
        let tick_interval = self.profile.autoscaler_tick_interval_ms.max(1);
        if tick_interval <= horizon_ms {
            self.push_event(tick_interval, DesEventKind::AutoscalerTick);
        }

        while let Some(Reverse(event)) = self.queue.pop() {
            if event.at_ms > horizon_ms {
                break;
            }
            self.advance_accounting_to(event.at_ms);
            self.clock.set(event.at_ms);
            self.total_events_processed = self.total_events_processed.saturating_add(1);
            self.hasher.write_u64(event.at_ms);
            self.hasher.write_u64(event.seq);

            match event.kind {
                DesEventKind::AutoscalerTick => {
                    self.handle_autoscaler_tick(event.at_ms, horizon_ms);
                }
                DesEventKind::Trace(trace_kind) => {
                    self.handle_trace_event(event.at_ms, trace_kind);
                }
                DesEventKind::WorkerStateAdvance {
                    instance_id,
                    next_state,
                } => {
                    self.handle_worker_state_advance(event.at_ms, &instance_id, next_state);
                }
                DesEventKind::JobComplete { job_id, attempt } => {
                    self.handle_job_complete(event.at_ms, job_id, attempt);
                }
                DesEventKind::JobQueueTimeout { job_id } => {
                    self.handle_job_timeout(event.at_ms, job_id);
                }
                DesEventKind::SpotTerminate { instance_id } => {
                    self.handle_spot_terminate(event.at_ms, &instance_id);
                }
                DesEventKind::StockoutEnd {
                    machine_type,
                    capacity_type,
                    availability_zone,
                } => {
                    self.driver.clear_stockout_cap(
                        &machine_type,
                        capacity_type,
                        availability_zone.as_deref(),
                    );
                    self.hasher.write_u64(0x5002);
                    self.hasher.write_str(&machine_type);
                }
                DesEventKind::RegionBlackoutEnd { region } => {
                    self.handle_region_blackout_end(event.at_ms, &region);
                }
            }
        }

        // Advance final accounting to horizon.
        self.advance_accounting_to(horizon_ms);
        self.clock.set(horizon_ms);

        self.build_scorecard(horizon_ms)
    }

    fn push_event(&mut self, at_ms: u64, kind: DesEventKind) {
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        self.queue.push(Reverse(DesEvent { at_ms, seq, kind }));
    }

    fn lease_at(&self, now_ms: u64) -> LeaseToken {
        LeaseToken {
            owner_id: "des-autoscaler-0".to_owned(),
            region: self.profile.region.clone(),
            fencing_token: 1,
            expires_at_unix_ms: now_ms.saturating_add(60_000),
        }
    }

    fn seed_initial_fleet(&mut self) {
        let Some(default_class) = self.profile.classes.first().cloned() else {
            return;
        };
        let mt = default_class.catalog_entry.machine_type().to_owned();
        let mut seeded_ids = Vec::new();

        for _ in 0..self.profile.initial_on_demand_workers {
            if let Some(inst) = self
                .driver
                .seed_initial_instance(&mt, CapacityType::OnDemand, 0)
            {
                seeded_ids.push(inst);
            }
        }
        for _ in 0..self.profile.initial_spot_workers {
            if let Some(inst) = self
                .driver
                .seed_initial_instance(&mt, CapacityType::Spot, 0)
            {
                seeded_ids.push(inst);
            }
        }

        if seeded_ids.is_empty() {
            return;
        }

        let lease = self.lease_at(0);
        let _ = self.core.reconcile_startup(&lease);

        for inst in seeded_ids {
            // Reconcile adopted Running instances as Joining; promote them to Active at t=0.
            let _ = self
                .core
                .transition_worker(&inst.instance_id, WorkerLifecycleState::Active);
            self.register_worker_runtime(&inst, true);
        }
        self.update_peak_workers();
    }

    fn register_worker_runtime(&mut self, inst: &CloudInstance, is_active: bool) {
        let Some(class) = self.profile.class_by_name(&inst.machine_type) else {
            return;
        };
        let entry = &class.catalog_entry;
        let hourly_cost = self
            .profile
            .hourly_cost_micros(&inst.machine_type, inst.capacity_type);
        self.workers.insert(
            inst.instance_id.clone(),
            SimWorkerRuntime {
                machine_type: inst.machine_type.clone(),
                arch: entry.arch(),
                capacity_type: inst.capacity_type,
                availability_zone: inst.availability_zone.clone(),
                total_cpu_millis: u64::from(entry.cpu_millis()),
                total_ram_mib: entry.memory_mib(),
                used_cpu_millis: 0,
                used_ram_mib: 0,
                hourly_cost_micros: hourly_cost,
                running_jobs: Vec::new(),
                live_for_billing: true,
                active_for_util: is_active,
            },
        );
    }

    fn advance_accounting_to(&mut self, now_ms: u64) {
        if now_ms <= self.last_accounting_ms {
            return;
        }
        let dt = u128::from(now_ms - self.last_accounting_ms);
        self.last_accounting_ms = now_ms;

        let mut live_count = 0u128;
        let mut cost_rate_micros = 0u128;
        let mut active_cpu = 0u128;
        let mut used_cpu = 0u128;

        for w in self.workers.values() {
            if w.live_for_billing {
                live_count += 1;
                cost_rate_micros += u128::from(w.hourly_cost_micros);
            }
            if w.active_for_util {
                active_cpu += u128::from(w.total_cpu_millis);
                used_cpu += u128::from(w.used_cpu_millis);
            }
        }

        self.total_instance_ms += live_count * dt;
        self.total_cost_micro_ms += cost_rate_micros * dt;
        self.total_active_cpu_ms += active_cpu * dt;
        self.total_used_cpu_ms += used_cpu * dt;
    }

    fn update_peak_workers(&mut self) {
        let live = self.workers.values().filter(|w| w.live_for_billing).count() as u32;
        if live > self.peak_workers {
            self.peak_workers = live;
        }
    }

    fn handle_trace_event(&mut self, now_ms: u64, kind: TraceEventKind) {
        match kind {
            TraceEventKind::JobArrival {
                tier,
                arch,
                vcpus_millis,
                ram_mib,
                duration_ms,
                sensitive,
            } => {
                self.handle_job_arrival(
                    now_ms,
                    tier,
                    arch,
                    vcpus_millis,
                    ram_mib,
                    duration_ms,
                    sensitive,
                );
            }
            TraceEventKind::SpotReclaimWave {
                fraction_bps,
                notice_ms,
                availability_zone,
            } => {
                self.handle_spot_reclaim_wave(
                    now_ms,
                    fraction_bps,
                    notice_ms,
                    availability_zone.as_deref(),
                );
            }
            TraceEventKind::RegionBlackout {
                region,
                duration_ms,
            } => {
                self.handle_region_blackout_start(now_ms, region, duration_ms);
            }
            TraceEventKind::StockoutWindow {
                machine_type,
                capacity_type,
                availability_zone,
                duration_ms,
                available_cap,
            } => {
                self.hasher.write_u64(0x5001);
                self.hasher.write_str(&machine_type);
                self.hasher.write_u64(u64::from(available_cap));
                self.driver.set_stockout_cap(
                    machine_type.clone(),
                    capacity_type,
                    availability_zone.clone(),
                    available_cap,
                );
                self.push_event(
                    now_ms.saturating_add(duration_ms),
                    DesEventKind::StockoutEnd {
                        machine_type,
                        capacity_type,
                        availability_zone,
                    },
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_job_arrival(
        &mut self,
        now_ms: u64,
        tier: JobTier,
        arch: HostArch,
        vcpus_millis: u64,
        ram_mib: u64,
        duration_ms: u64,
        sensitive: bool,
    ) {
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.total_jobs = self.total_jobs.saturating_add(1);

        let mut job = SimJob {
            tier,
            arch,
            vcpus_millis,
            ram_mib,
            remaining_duration_ms: duration_ms.max(1),
            arrived_at_ms: now_ms,
            started_at_ms: None,
            last_started_at_ms: None,
            placement_attempt: 0,
            sensitive,
            lifecycle: JobLifecycleState::Pending,
            assigned_worker: None,
            slo_breached: false,
        };

        self.hasher.write_u64(0x1001);
        self.hasher.write_u64(job_id);
        self.hasher.write_u64(vcpus_millis);

        if self.region_state.is_blackout() {
            if let Ok(next) = job
                .lifecycle
                .try_transition(JobLifecycleState::RegionBlackout)
            {
                job.lifecycle = next;
            }
            if !tier.is_reclaimable() && sensitive {
                job.slo_breached = true;
                self.on_demand_slo_breaches = self.on_demand_slo_breaches.saturating_add(1);
            }
            self.jobs.insert(job_id, job);
            self.pending_queue.push_back(job_id);
            self.push_event(
                now_ms.saturating_add(self.profile.default_job_timeout_ms),
                DesEventKind::JobQueueTimeout { job_id },
            );
            return;
        }

        self.jobs.insert(job_id, job);
        if !self.try_place_job(now_ms, job_id) {
            self.pending_queue.push_back(job_id);
            self.push_event(
                now_ms.saturating_add(self.profile.default_job_timeout_ms),
                DesEventKind::JobQueueTimeout { job_id },
            );
        }
    }

    fn try_place_job(&mut self, now_ms: u64, job_id: u64) -> bool {
        if !self.region_state.accepts_new_placements() {
            return false;
        }
        let Some(job) = self.jobs.get(&job_id) else {
            return false;
        };
        if job.lifecycle != JobLifecycleState::Pending {
            return false;
        }
        let tier = job.tier;
        let arch = job.arch;
        let need_cpu = job.vcpus_millis;
        let need_ram = job.ram_mib;

        // Select best-fit active worker deterministically.
        // CRITICAL INVARIANT: OnDemand jobs NEVER land on reclaimable (Spot) workers.
        let mut best: Option<(u8, u64, String)> = None;
        for (id, w) in &self.workers {
            let Some(tracked) = self.core.worker(id) else {
                continue;
            };
            if !tracked.lifecycle.accepts_placements() {
                continue;
            }
            if w.arch != arch {
                continue;
            }
            if !tier.is_reclaimable() && w.capacity_type.is_reclaimable() {
                continue;
            }
            let avail_cpu = w.total_cpu_millis.saturating_sub(w.used_cpu_millis);
            let avail_ram = w.total_ram_mib.saturating_sub(w.used_ram_mib);
            if avail_cpu < need_cpu || avail_ram < need_ram {
                continue;
            }

            // Reclaimable jobs prefer Spot workers (rank 0) over OnDemand overflow (rank 1).
            let cap_rank = if tier.is_reclaimable() {
                u8::from(!w.capacity_type.is_reclaimable())
            } else {
                0
            };
            let rem_cpu = avail_cpu - need_cpu;
            let candidate = (cap_rank, rem_cpu, id.clone());
            if best.as_ref().is_none_or(|cur| candidate < *cur) {
                best = Some(candidate);
            }
        }

        let Some((_, _, worker_id)) = best else {
            return false;
        };

        // Sanity assertion enforcing the non-reclaimable isolation invariant.
        let worker_cap = self.workers[&worker_id].capacity_type;
        assert!(
            tier.is_reclaimable() || !worker_cap.is_reclaimable(),
            "DES invariant violation: OnDemand job {job_id} placed on reclaimable worker {worker_id}"
        );

        let Some(job_mut) = self.jobs.get_mut(&job_id) else {
            return false;
        };
        let Ok(placed) = job_mut.lifecycle.try_transition(JobLifecycleState::Placed) else {
            return false;
        };
        let Ok(running) = placed.try_transition(JobLifecycleState::Running) else {
            return false;
        };
        job_mut.lifecycle = running;
        job_mut.assigned_worker = Some(worker_id.clone());
        job_mut.placement_attempt = job_mut.placement_attempt.saturating_add(1);
        job_mut.last_started_at_ms = Some(now_ms);
        let attempt = job_mut.placement_attempt;
        let first_admission = job_mut.started_at_ms.is_none();
        if first_admission {
            let wait_ms = now_ms.saturating_sub(job_mut.arrived_at_ms);
            job_mut.started_at_ms = Some(now_ms);
            self.admitted_jobs = self.admitted_jobs.saturating_add(1);
            self.wait_samples_ms.push(wait_ms);
            if !tier.is_reclaimable()
                && job_mut.sensitive
                && wait_ms > self.profile.on_demand_slo_wait_ms
                && !job_mut.slo_breached
            {
                job_mut.slo_breached = true;
                self.on_demand_slo_breaches = self.on_demand_slo_breaches.saturating_add(1);
            }
        }
        let duration = job_mut.remaining_duration_ms;

        if let Some(w) = self.workers.get_mut(&worker_id) {
            w.used_cpu_millis = w.used_cpu_millis.saturating_add(need_cpu);
            w.used_ram_mib = w.used_ram_mib.saturating_add(need_ram);
            w.running_jobs.push(job_id);
            let _ = self.core.update_worker_load(
                &worker_id,
                w.running_jobs.len() as u32,
                w.used_cpu_millis,
                w.used_ram_mib,
                0,
                0,
            );
        }

        self.hasher.write_u64(0x1002);
        self.hasher.write_u64(job_id);
        self.hasher.write_str(&worker_id);

        self.push_event(
            now_ms.saturating_add(duration),
            DesEventKind::JobComplete { job_id, attempt },
        );
        true
    }

    fn drain_pending_queue(&mut self, now_ms: u64) {
        if !self.region_state.accepts_new_placements() || self.pending_queue.is_empty() {
            return;
        }
        let mut remaining = VecDeque::with_capacity(self.pending_queue.len());
        while let Some(job_id) = self.pending_queue.pop_front() {
            let still_pending = self
                .jobs
                .get(&job_id)
                .is_some_and(|j| j.lifecycle == JobLifecycleState::Pending);
            if !still_pending {
                continue;
            }
            if !self.try_place_job(now_ms, job_id) {
                remaining.push_back(job_id);
            }
        }
        self.pending_queue = remaining;
    }

    fn handle_job_complete(&mut self, now_ms: u64, job_id: u64, attempt: u32) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if job.lifecycle != JobLifecycleState::Running || job.placement_attempt != attempt {
            return;
        }
        let Ok(exited) = job.lifecycle.try_transition(JobLifecycleState::Exited) else {
            return;
        };
        job.lifecycle = exited;
        job.remaining_duration_ms = 0;
        let worker_id = job.assigned_worker.take();
        let cpu = job.vcpus_millis;
        let ram = job.ram_mib;

        if let Some(wid) = worker_id
            && let Some(w) = self.workers.get_mut(&wid)
        {
            w.used_cpu_millis = w.used_cpu_millis.saturating_sub(cpu);
            w.used_ram_mib = w.used_ram_mib.saturating_sub(ram);
            if let Some(pos) = w.running_jobs.iter().position(|&id| id == job_id) {
                w.running_jobs.swap_remove(pos);
            }
            let _ = self.core.update_worker_load(
                &wid,
                w.running_jobs.len() as u32,
                w.used_cpu_millis,
                w.used_ram_mib,
                0,
                0,
            );
        }

        self.hasher.write_u64(0x1003);
        self.hasher.write_u64(job_id);
        self.jobs.remove(&job_id);

        self.drain_pending_queue(now_ms);
    }

    fn handle_job_timeout(&mut self, now_ms: u64, job_id: u64) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if !matches!(
            job.lifecycle,
            JobLifecycleState::Pending | JobLifecycleState::RegionBlackout
        ) {
            return;
        }
        if let Ok(cancelled) = job.lifecycle.try_transition(JobLifecycleState::Cancelled) {
            job.lifecycle = cancelled;
        }
        self.rejected_or_timed_out_jobs = self.rejected_or_timed_out_jobs.saturating_add(1);
        if !job.tier.is_reclaimable() && !job.slo_breached {
            job.slo_breached = true;
            self.on_demand_slo_breaches = self.on_demand_slo_breaches.saturating_add(1);
        }
        self.hasher.write_u64(0x1004);
        self.hasher.write_u64(job_id);
        self.hasher.write_u64(now_ms);
        self.jobs.remove(&job_id);
    }

    fn handle_worker_state_advance(
        &mut self,
        now_ms: u64,
        instance_id: &str,
        next_state: WorkerLifecycleState,
    ) {
        if self
            .core
            .transition_worker(instance_id, next_state)
            .is_err()
        {
            return;
        }
        self.hasher.write_u64(0x2001);
        self.hasher.write_str(instance_id);

        match next_state {
            WorkerLifecycleState::Attesting => {
                self.driver
                    .set_instance_state(instance_id, ProviderInstanceState::Running);
                if let Some(mt) = self
                    .workers
                    .get(instance_id)
                    .map(|w| w.machine_type.clone())
                    && let Some(class) = self.profile.class_by_name(&mt)
                {
                    let delay = class.attest_to_join_ms.sample(&mut self.rng);
                    self.push_event(
                        now_ms.saturating_add(delay),
                        DesEventKind::WorkerStateAdvance {
                            instance_id: instance_id.to_owned(),
                            next_state: WorkerLifecycleState::Joining,
                        },
                    );
                }
            }
            WorkerLifecycleState::Joining => {
                if let Some(mt) = self
                    .workers
                    .get(instance_id)
                    .map(|w| w.machine_type.clone())
                    && let Some(class) = self.profile.class_by_name(&mt)
                {
                    let delay = class.join_to_active_ms.sample(&mut self.rng);
                    self.push_event(
                        now_ms.saturating_add(delay),
                        DesEventKind::WorkerStateAdvance {
                            instance_id: instance_id.to_owned(),
                            next_state: WorkerLifecycleState::Active,
                        },
                    );
                }
            }
            WorkerLifecycleState::Active => {
                if let Some(w) = self.workers.get_mut(instance_id) {
                    w.active_for_util = true;
                }
                self.drain_pending_queue(now_ms);
            }
            _ => {}
        }
    }

    fn handle_spot_reclaim_wave(
        &mut self,
        now_ms: u64,
        fraction_bps: u32,
        notice_ms: u64,
        availability_zone: Option<&str>,
    ) {
        let active_spot: Vec<String> = self
            .workers
            .iter()
            .filter_map(|(id, w)| {
                if !w.capacity_type.is_reclaimable() {
                    return None;
                }
                if let Some(az) = availability_zone
                    && w.availability_zone != az
                {
                    return None;
                }
                let tracked = self.core.worker(id)?;
                if tracked.lifecycle == WorkerLifecycleState::Active {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();

        if active_spot.is_empty() || fraction_bps == 0 {
            return;
        }

        let target_count = (((active_spot.len() as u64) * u64::from(fraction_bps.min(10_000)))
            .div_ceil(10_000)) as usize;
        let target_count = target_count.max(1).min(active_spot.len());
        let deadline_ms = now_ms.saturating_add(notice_ms.max(1));

        self.hasher.write_u64(0x3001);
        self.hasher.write_u64(target_count as u64);

        for id in active_spot.into_iter().take(target_count) {
            if self
                .core
                .on_spot_interruption_notice(&id, deadline_ms)
                .is_err()
            {
                continue;
            }
            self.spot_reclaims = self.spot_reclaims.saturating_add(1);
            self.hasher.write_str(&id);

            // Gracefully evacuate running jobs on this spot worker back to Pending for re-placement.
            let evacuated_jobs = if let Some(w) = self.workers.get_mut(&id) {
                w.active_for_util = false;
                w.used_cpu_millis = 0;
                w.used_ram_mib = 0;
                std::mem::take(&mut w.running_jobs)
            } else {
                Vec::new()
            };

            let _ = self.core.update_worker_load(&id, 0, 0, 0, 0, 0);

            for job_id in evacuated_jobs {
                if let Some(job) = self.jobs.get_mut(&job_id)
                    && job.lifecycle == JobLifecycleState::Running
                {
                    // Running -> Stopping -> Stopped -> Pending
                    if let Ok(s1) = job.lifecycle.try_transition(JobLifecycleState::Stopping)
                        && let Ok(s2) = s1.try_transition(JobLifecycleState::Stopped)
                        && let Ok(s3) = s2.try_transition(JobLifecycleState::Pending)
                    {
                        if let Some(started) = job.last_started_at_ms.take() {
                            let elapsed = now_ms.saturating_sub(started);
                            job.remaining_duration_ms =
                                job.remaining_duration_ms.saturating_sub(elapsed).max(1);
                        }
                        job.lifecycle = s3;
                        job.assigned_worker = None;
                        self.pending_queue.push_front(job_id);
                    }
                }
            }

            // Schedule hard cloud termination at the spot reclaim deadline.
            self.push_event(
                deadline_ms,
                DesEventKind::SpotTerminate {
                    instance_id: id.clone(),
                },
            );
        }

        // Immediately try to re-place evacuated jobs on remaining healthy capacity.
        self.drain_pending_queue(now_ms);
    }

    fn handle_spot_terminate(&mut self, now_ms: u64, instance_id: &str) {
        self.driver.force_terminate_instance(instance_id);
        if let Some(tracked) = self.core.worker(instance_id)
            && !tracked.lifecycle.is_terminal()
        {
            let target = if tracked.lifecycle == WorkerLifecycleState::Terminating {
                WorkerLifecycleState::Terminated
            } else {
                WorkerLifecycleState::Lost
            };
            let _ = self.core.transition_worker(instance_id, target);
        }
        if let Some(w) = self.workers.get_mut(instance_id) {
            w.live_for_billing = false;
            w.active_for_util = false;
        }
        self.hasher.write_u64(0x3002);
        self.hasher.write_str(instance_id);
        self.hasher.write_u64(now_ms);
    }

    fn handle_region_blackout_start(&mut self, now_ms: u64, region: String, duration_ms: u64) {
        if region != self.profile.region {
            return;
        }
        if let Ok(next) = self
            .region_state
            .try_transition(RegionLifecycleState::Blackout)
        {
            self.region_state = next;
        }
        self.driver.set_region_blackout(true);
        self.hasher.write_u64(0x4001);
        self.hasher.write_str(&region);
        self.push_event(
            now_ms.saturating_add(duration_ms),
            DesEventKind::RegionBlackoutEnd { region },
        );
    }

    fn handle_region_blackout_end(&mut self, now_ms: u64, region: &str) {
        if region != self.profile.region {
            return;
        }
        if let Ok(rec) = self
            .region_state
            .try_transition(RegionLifecycleState::Recovering)
            && let Ok(active) = rec.try_transition(RegionLifecycleState::Active)
        {
            self.region_state = active;
        }
        self.driver.set_region_blackout(false);
        // Move any blackout-stalled jobs back to Pending.
        for job in self.jobs.values_mut() {
            if job.lifecycle == JobLifecycleState::RegionBlackout
                && let Ok(pending) = job.lifecycle.try_transition(JobLifecycleState::Pending)
            {
                job.lifecycle = pending;
            }
        }
        self.hasher.write_u64(0x4002);
        self.hasher.write_str(region);
        self.drain_pending_queue(now_ms);
    }

    fn build_demand_snapshot(&self) -> FleetDemandSnapshot {
        struct DemandAccum {
            tier: JobTier,
            arch: HostArch,
            count: u32,
            cpu_millis: u64,
            ram_mib: u64,
        }

        let mut passive_map: BTreeMap<(u8, u8), DemandAccum> = BTreeMap::new();
        let mut pending_map: BTreeMap<(u8, u8), DemandAccum> = BTreeMap::new();

        let tier_key = |t: JobTier| -> u8 {
            match t {
                JobTier::OnDemand => 0,
                JobTier::Spot => 1,
                JobTier::Batch => 2,
            }
        };

        for job in self.jobs.values() {
            let k = (tier_key(job.tier), arch_rank(job.arch));
            let target = match job.lifecycle {
                JobLifecycleState::Running | JobLifecycleState::Placed => &mut passive_map,
                JobLifecycleState::Pending => &mut pending_map,
                _ => continue,
            };
            let e = target.entry(k).or_insert(DemandAccum {
                tier: job.tier,
                arch: job.arch,
                count: 0,
                cpu_millis: 0,
                ram_mib: 0,
            });
            e.count = e.count.saturating_add(1);
            e.cpu_millis = e.cpu_millis.saturating_add(job.vcpus_millis);
            e.ram_mib = e.ram_mib.saturating_add(job.ram_mib);
        }

        let passive = passive_map
            .into_values()
            .map(|a| DemandBucket::cpu(a.tier, a.arch, a.count, a.cpu_millis, a.ram_mib, 0))
            .collect();
        let pending_waiting = pending_map
            .into_values()
            .map(|a| DemandBucket::cpu(a.tier, a.arch, a.count, a.cpu_millis, a.ram_mib, 0))
            .collect();

        FleetDemandSnapshot {
            passive,
            pending_waiting,
        }
    }

    fn handle_autoscaler_tick(&mut self, now_ms: u64, horizon_ms: u64) {
        let demand = self.build_demand_snapshot();
        let lease = self.lease_at(now_ms);

        match self.core.step(&lease, &demand) {
            Ok(report) => self.apply_tick_report(now_ms, report),
            Err(AutoscalerFleetError::Cloud(CloudError::ProviderUnavailable(_))) => {
                // Expected during RegionBlackout.
                self.hasher.write_u64(0x6000);
            }
            Err(_) => {
                self.hasher.write_u64(0x6fff);
            }
        }

        let next_tick = now_ms.saturating_add(self.profile.autoscaler_tick_interval_ms.max(1));
        if next_tick <= horizon_ms {
            self.push_event(next_tick, DesEventKind::AutoscalerTick);
        }
    }

    fn apply_tick_report(&mut self, now_ms: u64, report: AutoscalerTickReport) {
        self.hasher.write_u64(0x6001);
        self.hasher.write_u64(report.tick_seq);
        self.hasher.write_u64(report.launched.len() as u64);
        self.hasher.write_u64(report.drains_started.len() as u64);
        self.hasher
            .write_u64(report.terminations_confirmed.len() as u64);

        for inst in &report.launched {
            self.scale_up_actions = self.scale_up_actions.saturating_add(1);
            self.register_worker_runtime(inst, false);
            if let Some(class) = self.profile.class_by_name(&inst.machine_type) {
                let arch_key = arch_rank(class.catalog_entry.arch());
                if self
                    .cheapest_class_by_arch
                    .get(&arch_key)
                    .is_some_and(|primary| primary != &inst.machine_type)
                {
                    self.fallback_class_launches = self.fallback_class_launches.saturating_add(1);
                }
                let delay = class.provision_to_attest_ms.sample(&mut self.rng);
                self.push_event(
                    now_ms.saturating_add(delay),
                    DesEventKind::WorkerStateAdvance {
                        instance_id: inst.instance_id.clone(),
                        next_state: WorkerLifecycleState::Attesting,
                    },
                );
            }
            self.hasher.write_str(&inst.instance_id);
            self.hasher.write_str(&inst.machine_type);
        }

        for ice in &report.insufficient_capacity {
            self.stockout_events = self.stockout_events.saturating_add(1);
            self.hasher.write_u64(0x6002);
            self.hasher.write_str(&ice.machine_type);
        }

        for drain in &report.drains_started {
            if drain.reason == DrainReason::IdleScaleDown {
                self.scale_down_actions = self.scale_down_actions.saturating_add(1);
            }
            if let Some(w) = self.workers.get_mut(&drain.instance_id) {
                w.active_for_util = false;
            }
            self.hasher.write_u64(0x6003);
            self.hasher.write_str(&drain.instance_id);
        }

        for term_id in &report.terminations_confirmed {
            if let Some(w) = self.workers.get_mut(term_id) {
                w.live_for_billing = false;
                w.active_for_util = false;
            }
            self.hasher.write_u64(0x6004);
            self.hasher.write_str(term_id);
        }

        self.update_peak_workers();
    }

    fn build_scorecard(&mut self, horizon_ms: u64) -> DesScorecard {
        self.wait_samples_ms.sort_unstable();
        let queued_jobs_p99_wait_ms = if self.wait_samples_ms.is_empty() {
            0
        } else {
            let idx = ((self.wait_samples_ms.len() * 99) / 100).min(self.wait_samples_ms.len() - 1);
            self.wait_samples_ms[idx]
        };

        let total_instance_hours = (self.total_instance_ms as f64) / (MS_PER_HOUR as f64);
        // 1 millicent = 10 micro-dollars; total_cost_micro_ms is (micro-dollars/hr) * ms.
        let total_cost_millicents = (self.total_cost_micro_ms / (u128::from(MS_PER_HOUR) * 10))
            .try_into()
            .unwrap_or(u64::MAX);

        let mean_cpu_utilization_bps = (self.total_used_cpu_ms * 10_000)
            .checked_div(self.total_active_cpu_ms)
            .map_or(0, |v| v.min(10_000) as u32);

        // Mix final summary into digest.
        self.hasher.write_u64(self.total_jobs);
        self.hasher.write_u64(self.admitted_jobs);
        self.hasher.write_u64(queued_jobs_p99_wait_ms);
        self.hasher.write_u64(total_cost_millicents);
        self.hasher.write_u64(u64::from(mean_cpu_utilization_bps));

        DesScorecard {
            simulated_duration_ms: horizon_ms,
            total_jobs: self.total_jobs,
            admitted_jobs: self.admitted_jobs,
            queued_jobs_p99_wait_ms,
            rejected_or_timed_out_jobs: self.rejected_or_timed_out_jobs,
            on_demand_slo_breaches: self.on_demand_slo_breaches,
            spot_reclaims: self.spot_reclaims,
            stockout_events: self.stockout_events,
            total_instance_hours,
            total_cost_millicents,
            mean_cpu_utilization_bps,
            peak_workers: self.peak_workers,
            scale_up_actions: self.scale_up_actions,
            scale_down_actions: self.scale_down_actions,
            state_digest: self.hasher.finish(),
            total_events_processed: self.total_events_processed,
            fallback_class_launches: self.fallback_class_launches,
        }
    }
}
