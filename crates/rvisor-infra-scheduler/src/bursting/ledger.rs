use std::collections::BTreeMap;

use rvisor_protocol::{HostArch, JobId, JobRuntime, JobTier, WorkerId};

use super::constraints::{BPS_SCALE, ConstraintError, JobPlacementConstraints};
use super::estimator::{TrackedJobUsage, UsageEstimator, UsageObservation};

/// Static + dynamic hardware profile of a worker tracked by [`WorkerCapacityLedger`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerHardwareProfile {
    pub vivid: bool,
    pub vivid_partial_restore: bool,
    pub worker_id: WorkerId,
    pub arch: HostArch,
    pub cpu_caps: u64,
    pub cpu_perf_score: f32,
    pub gpu_kind: Option<String>,
    pub gpu_total: u16,
    pub region: String,
    pub reclaimable: bool,
    pub draining: bool,
    /// When `true`, this worker belongs to the predefined NUMA/chiplet-isolated
    /// pool reserved exclusively for non-bursting `sensitive` jobs.
    pub sensitive_numa_isolated: bool,
    pub allocatable_cpu_millis: u32,
    pub allocatable_memory_mib: u64,
    pub allocatable_disk_mib: u64,
}

/// Point-in-time snapshot of both capacity ledgers on a worker.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WorkerLedgerSnapshot {
    pub worker_id: WorkerId,
    pub guaranteed_free_cpu_millis: u32,
    pub guaranteed_free_memory_mib: u64,
    pub effective_free_cpu_millis: u32,
    pub effective_free_memory_mib: u64,
    pub disk_free_mib: u64,
    pub gpu_free: u16,
    pub active_jobs: usize,
    /// Maximum latest memory PSI `some avg10` across active jobs in basis points (`0..=10_000`).
    pub max_psi_mem_some_avg10_bps: u16,
    /// Maximum latest CPU PSI `some avg10` across active jobs in basis points (`0..=10_000`).
    pub max_psi_cpu_some_avg10_bps: u16,
}

impl WorkerLedgerSnapshot {
    /// PSI-penalized effective RAM headroom in MiB:
    /// `effective_free_memory_mib * (BPS_SCALE - max_psi_mem_some_avg10_bps) / BPS_SCALE`.
    #[inline]
    pub const fn psi_adjusted_free_memory_mib(&self) -> u64 {
        let psi = if (self.max_psi_mem_some_avg10_bps as u64) > BPS_SCALE {
            BPS_SCALE
        } else {
            self.max_psi_mem_some_avg10_bps as u64
        };
        self.effective_free_memory_mib
            .saturating_mul(BPS_SCALE - psi)
            / BPS_SCALE
    }

    /// PSI-penalized effective CPU headroom in milli-vCPUs:
    /// `effective_free_cpu_millis * (BPS_SCALE - max_psi_cpu_some_avg10_bps) / BPS_SCALE`.
    #[inline]
    pub const fn psi_adjusted_free_cpu_millis(&self) -> u32 {
        let psi = if (self.max_psi_cpu_some_avg10_bps as u64) > BPS_SCALE {
            BPS_SCALE
        } else {
            self.max_psi_cpu_some_avg10_bps as u64
        };
        ((self.effective_free_cpu_millis as u64).saturating_mul(BPS_SCALE - psi) / BPS_SCALE) as u32
    }
}

/// Reason a worker failed the non-overridable hard feasibility guardrail.
#[derive(Clone, Debug, PartialEq)]
pub enum FeasibilityReject {
    InvalidConstraints(ConstraintError),
    WorkerDraining,
    OnDemandOnReclaimableWorker,
    SensitiveRequiresIsolatedPool,
    NonSensitiveBlockedFromIsolatedPool,
    ArchMismatch {
        required: HostArch,
        actual: HostArch,
    },
    CpuCapsMissing {
        required: u64,
        actual: u64,
    },
    CpuPerfScoreTooLow {
        required: f32,
        actual: f32,
    },
    RegionMismatch {
        required: String,
        actual: String,
    },
    GpuMismatch,
    InsufficientGpu {
        required: u16,
        free: u16,
    },
    InsufficientDisk {
        required_mib: u64,
        free_mib: u64,
    },
    InsufficientGuaranteedCpu {
        required_millis: u32,
        free_millis: u32,
    },
    InsufficientGuaranteedRam {
        required_mib: u64,
        free_mib: u64,
    },
    InsufficientEffectiveCpu {
        required_millis: u32,
        free_millis: u32,
    },
    InsufficientEffectiveRam {
        required_mib: u64,
        free_mib: u64,
    },
    /// The worker cannot run this job or restore its snapshot.
    UnsupportedRuntime(JobRuntime),
}

/// Two-ledger capacity tracker for a single worker.
///
/// Maintains:
/// 1. **Guaranteed ledger**: `allocatable - sum(on_demand.requested)` (`Spot` and
///    `Batch` consume **0** guaranteed capacity).
/// 2. **Effective ledger**: `allocatable - sum(usage_estimator(job, now))` over all
///    placed jobs (accounting for both nested `warden` + `guest` cgroup RSS and
///    initial startup reservation weights before the first heartbeat).
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerCapacityLedger {
    pub profile: WorkerHardwareProfile,
    jobs: BTreeMap<JobId, TrackedJobUsage>,
}

impl WorkerCapacityLedger {
    /// Creates an empty capacity ledger for `profile`.
    pub fn new(profile: WorkerHardwareProfile) -> Self {
        Self {
            profile,
            jobs: BTreeMap::new(),
        }
    }

    /// Returns the number of placed jobs currently tracked on this worker.
    #[inline]
    pub fn job_count(&self) -> usize {
        self.jobs.len()
    }

    /// Looks up a placed job's core-owned usage record.
    #[inline]
    pub fn job(&self, job_id: JobId) -> Option<&TrackedJobUsage> {
        self.jobs.get(&job_id)
    }

    /// Iterates all placed jobs in deterministic [`JobId`] order.
    #[inline]
    pub fn jobs(&self) -> impl Iterator<Item = (&JobId, &TrackedJobUsage)> {
        self.jobs.iter()
    }

    /// Guaranteed free CPU: `allocatable - sum(on_demand.vcpus_requested_millis)`.
    pub fn guaranteed_free_cpu_millis(&self) -> u32 {
        let used: u32 = self
            .jobs
            .values()
            .filter(|j| j.constraints.consumes_guaranteed_ledger())
            .fold(0u32, |acc, j| {
                acc.saturating_add(j.constraints.vcpus_requested_millis)
            });
        self.profile.allocatable_cpu_millis.saturating_sub(used)
    }

    /// Guaranteed free RAM: `allocatable - sum(on_demand.ram_requested_mib)`.
    pub fn guaranteed_free_memory_mib(&self) -> u64 {
        let used: u64 = self
            .jobs
            .values()
            .filter(|j| j.constraints.consumes_guaranteed_ledger())
            .fold(0u64, |acc, j| {
                acc.saturating_add(j.constraints.ram_requested_mib)
            });
        self.profile.allocatable_memory_mib.saturating_sub(used)
    }

    /// Free ephemeral disk in MiB across all placed jobs.
    pub fn disk_free_mib(&self) -> u64 {
        let used: u64 = self
            .jobs
            .values()
            .fold(0u64, |acc, j| acc.saturating_add(j.constraints.disk_mib));
        self.profile.allocatable_disk_mib.saturating_sub(used)
    }

    /// Free GPUs across all placed jobs.
    pub fn gpu_free(&self) -> u16 {
        let used: u16 = self
            .jobs
            .values()
            .fold(0u16, |acc, j| acc.saturating_add(j.constraints.gpu_count));
        self.profile.gpu_total.saturating_sub(used)
    }

    /// Computes both guaranteed and effective free capacity using `estimator`.
    pub fn snapshot(
        &self,
        estimator: &dyn UsageEstimator,
        now_unix_ms: u64,
    ) -> WorkerLedgerSnapshot {
        let mut eff_cpu_used = 0u32;
        let mut eff_ram_used = 0u64;
        let mut max_psi_mem = 0u16;
        let mut max_psi_cpu = 0u16;
        for job in self.jobs.values() {
            let est = estimator.estimate(job, now_unix_ms);
            eff_cpu_used = eff_cpu_used.saturating_add(est.cpu_millis);
            eff_ram_used = eff_ram_used.saturating_add(est.ram_mib);
            if let Some(latest) = job.observations.latest() {
                max_psi_mem = max_psi_mem.max(latest.psi_mem_some_avg10_bps.min(BPS_SCALE as u16));
                max_psi_cpu = max_psi_cpu.max(latest.psi_cpu_some_avg10_bps.min(BPS_SCALE as u16));
            }
        }
        WorkerLedgerSnapshot {
            worker_id: self.profile.worker_id,
            guaranteed_free_cpu_millis: self.guaranteed_free_cpu_millis(),
            guaranteed_free_memory_mib: self.guaranteed_free_memory_mib(),
            effective_free_cpu_millis: self
                .profile
                .allocatable_cpu_millis
                .saturating_sub(eff_cpu_used),
            effective_free_memory_mib: self
                .profile
                .allocatable_memory_mib
                .saturating_sub(eff_ram_used),
            disk_free_mib: self.disk_free_mib(),
            gpu_free: self.gpu_free(),
            active_jobs: self.jobs.len(),
            max_psi_mem_some_avg10_bps: max_psi_mem,
            max_psi_cpu_some_avg10_bps: max_psi_cpu,
        }
    }

    /// Non-overridable hard feasibility guardrail checking hardware constraints,
    /// `sensitive` NUMA pool isolation, and both capacity ledgers.
    pub fn check_hard_feasibility(
        &self,
        constraints: &JobPlacementConstraints,
        estimator: &dyn UsageEstimator,
        now_unix_ms: u64,
    ) -> Result<WorkerLedgerSnapshot, FeasibilityReject> {
        constraints
            .validate()
            .map_err(FeasibilityReject::InvalidConstraints)?;

        if self.profile.draining {
            return Err(FeasibilityReject::WorkerDraining);
        }

        match constraints.tier {
            JobTier::OnDemand => {
                if self.profile.reclaimable {
                    return Err(FeasibilityReject::OnDemandOnReclaimableWorker);
                }
            }
            JobTier::Spot | JobTier::Batch => {}
        }

        // Strict bidirectional isolation for `sensitive_numa_isolated` worker pool.
        if constraints.sensitive {
            if !self.profile.sensitive_numa_isolated {
                return Err(FeasibilityReject::SensitiveRequiresIsolatedPool);
            }
        } else if self.profile.sensitive_numa_isolated {
            return Err(FeasibilityReject::NonSensitiveBlockedFromIsolatedPool);
        }

        if self.profile.arch != constraints.arch {
            return Err(FeasibilityReject::ArchMismatch {
                required: constraints.arch,
                actual: self.profile.arch,
            });
        }
        if (self.profile.cpu_caps & constraints.cpu_caps) != constraints.cpu_caps {
            return Err(FeasibilityReject::CpuCapsMissing {
                required: constraints.cpu_caps,
                actual: self.profile.cpu_caps,
            });
        }
        if self.profile.cpu_perf_score.is_nan()
            || self.profile.cpu_perf_score < constraints.min_cpu_perf_score
        {
            return Err(FeasibilityReject::CpuPerfScoreTooLow {
                required: constraints.min_cpu_perf_score,
                actual: self.profile.cpu_perf_score,
            });
        }
        if self.profile.region != constraints.region {
            return Err(FeasibilityReject::RegionMismatch {
                required: constraints.region.clone(),
                actual: self.profile.region.clone(),
            });
        }

        let snap = self.snapshot(estimator, now_unix_ms);

        if constraints.gpu_count > 0 {
            if constraints.gpu_kind.is_some() && self.profile.gpu_kind != constraints.gpu_kind {
                return Err(FeasibilityReject::GpuMismatch);
            }
            if snap.gpu_free < constraints.gpu_count {
                return Err(FeasibilityReject::InsufficientGpu {
                    required: constraints.gpu_count,
                    free: snap.gpu_free,
                });
            }
        }

        if snap.disk_free_mib < constraints.disk_mib {
            return Err(FeasibilityReject::InsufficientDisk {
                required_mib: constraints.disk_mib,
                free_mib: snap.disk_free_mib,
            });
        }

        let initial = estimator.initial_effective_charge(constraints);
        match constraints.tier {
            JobTier::OnDemand => {
                if snap.guaranteed_free_cpu_millis < constraints.vcpus_requested_millis {
                    return Err(FeasibilityReject::InsufficientGuaranteedCpu {
                        required_millis: constraints.vcpus_requested_millis,
                        free_millis: snap.guaranteed_free_cpu_millis,
                    });
                }
                if snap.guaranteed_free_memory_mib < constraints.ram_requested_mib {
                    return Err(FeasibilityReject::InsufficientGuaranteedRam {
                        required_mib: constraints.ram_requested_mib,
                        free_mib: snap.guaranteed_free_memory_mib,
                    });
                }
                if snap.effective_free_cpu_millis < initial.cpu_millis {
                    return Err(FeasibilityReject::InsufficientEffectiveCpu {
                        required_millis: initial.cpu_millis,
                        free_millis: snap.effective_free_cpu_millis,
                    });
                }
                if snap.effective_free_memory_mib < initial.ram_mib {
                    return Err(FeasibilityReject::InsufficientEffectiveRam {
                        required_mib: initial.ram_mib,
                        free_mib: snap.effective_free_memory_mib,
                    });
                }
            }
            JobTier::Spot | JobTier::Batch => {
                // Spot and Batch take 0 `guaranteed_free` and check only `effective_free`.
                if snap.effective_free_cpu_millis < initial.cpu_millis {
                    return Err(FeasibilityReject::InsufficientEffectiveCpu {
                        required_millis: initial.cpu_millis,
                        free_millis: snap.effective_free_cpu_millis,
                    });
                }
                if snap.effective_free_memory_mib < initial.ram_mib {
                    return Err(FeasibilityReject::InsufficientEffectiveRam {
                        required_mib: initial.ram_mib,
                        free_mib: snap.effective_free_memory_mib,
                    });
                }
            }
        }

        crate::stages::check_runtime(
            constraints.runtime,
            self.profile.vivid,
            self.profile.vivid_partial_restore,
        )
        .map_err(|_| FeasibilityReject::UnsupportedRuntime(constraints.runtime))?;
        Ok(snap)
    }

    /// Places a job onto this worker after enforcing [`Self::check_hard_feasibility`].
    pub fn place_job(
        &mut self,
        job_id: JobId,
        constraints: JobPlacementConstraints,
        estimator: &dyn UsageEstimator,
        now_unix_ms: u64,
    ) -> Result<WorkerLedgerSnapshot, FeasibilityReject> {
        let _ = self.check_hard_feasibility(&constraints, estimator, now_unix_ms)?;
        self.jobs.insert(
            job_id,
            TrackedJobUsage::new(job_id, now_unix_ms, constraints),
        );
        Ok(self.snapshot(estimator, now_unix_ms))
    }

    /// Removes a job from this worker ledger.
    pub fn remove_job(&mut self, job_id: JobId) -> Option<TrackedJobUsage> {
        self.jobs.remove(&job_id)
    }

    /// Records a raw heartbeat observation for a placed job into the core-owned ring.
    /// Returns `true` if the job was found.
    pub fn record_heartbeat_observation(&mut self, job_id: JobId, obs: UsageObservation) -> bool {
        if let Some(job) = self.jobs.get_mut(&job_id) {
            job.record_observation(obs);
            true
        } else {
            false
        }
    }
}
