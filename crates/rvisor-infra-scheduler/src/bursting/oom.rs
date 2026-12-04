use rvisor_protocol::{JobId, JobRuntime, JobTier, WorkerId};

/// Candidate job presented to [`WorkerOomCore`] under worker memory pressure.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OomCandidate {
    pub job_id: JobId,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub ram_requested_mib: u64,
    pub ram_limit_mib: u64,
    pub current_rss_mib: u64,
    pub warden_rss_mib: u64,
    pub guest_rss_mib: u64,
    pub psi_mem_some_avg10_bps: u16,
}

impl OomCandidate {
    /// Memory consumed above the job's requested baseline (`0` when not bursting).
    #[inline]
    pub const fn excess_over_requested_mib(&self) -> u64 {
        self.current_rss_mib.saturating_sub(self.ram_requested_mib)
    }

    /// Returns `true` if this candidate is a non-bursting `OnDemand` job
    /// (`tier == OnDemand && current_rss_mib <= ram_requested_mib`), which is
    /// strictly protected from OOM eviction whenever any bursting or `Spot`/`Batch`
    /// job exists on the worker.
    #[inline]
    pub const fn is_protected_on_demand(&self) -> bool {
        match self.tier {
            JobTier::OnDemand => self.current_rss_mib <= self.ram_requested_mib,
            JobTier::Spot | JobTier::Batch => false,
        }
    }
}

/// Input context for sans-I/O worker OOM victim selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OomContext {
    pub worker_id: WorkerId,
    pub needed_reclaim_mib: u64,
    pub candidates: Vec<OomCandidate>,
}

impl OomContext {
    /// Returns `true` if at least one candidate is NOT a protected non-bursting
    /// `OnDemand` job (i.e. at least one bursting `OnDemand` or `Spot`/`Batch` exists).
    pub fn has_unprotected_candidate(&self) -> bool {
        self.candidates.iter().any(|c| !c.is_protected_on_demand())
    }
}

/// Non-overridable OOM guardrail (`#687` Section 5):
///
/// A non-bursting `OnDemand` job (`tier == OnDemand && current_rss_mib <= ram_requested_mib`)
/// is strictly protected from eviction whenever ANY bursting job or `Spot`/`Batch` job
/// exists on the worker. Even a custom OOM hook cannot override this guardrail.
pub fn is_oom_eviction_allowed(ctx: &OomContext, victim_id: JobId) -> bool {
    let Some(victim) = ctx.candidates.iter().find(|c| c.job_id == victim_id) else {
        return false;
    };
    !(victim.is_protected_on_demand() && ctx.has_unprotected_candidate())
}

/// Configuration weights for [`WorkerOomCore`] tier-weighted `excess_over_requested` scoring.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OomPolicyConfig {
    /// Weight per MiB of `excess_over_requested` for `JobTier::OnDemand`.
    pub on_demand_excess_weight: u64,
    /// Weight per MiB of `excess_over_requested` for `JobTier::Spot`.
    pub spot_excess_weight: u64,
    /// Weight per MiB of `excess_over_requested` for `JobTier::Batch`.
    pub batch_excess_weight: u64,
    /// Secondary weight per MiB of total RSS for `JobTier::Spot` (breaks ties
    /// when `excess == 0` without overpowering a heavily bursting `OnDemand` job).
    pub spot_base_rss_weight: u64,
    /// Secondary weight per MiB of total RSS for `JobTier::Batch`.
    pub batch_base_rss_weight: u64,
}

impl Default for OomPolicyConfig {
    fn default() -> Self {
        Self {
            on_demand_excess_weight: 100,
            spot_excess_weight: 150,
            batch_excess_weight: 200,
            spot_base_rss_weight: 1,
            batch_base_rss_weight: 2,
        }
    }
}

/// Selected OOM eviction victim with its deterministic score.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OomEvictionDecision {
    pub job_id: JobId,
    pub score: u64,
    pub estimated_reclaim_mib: u64,
}

/// Sans-I/O worker OOM victim selector (`#687` Section 5).
///
/// Scores candidates by tier-weighted `excess_over_requested` (NOT hardcoded
/// spot-first) while strictly enforcing the non-overridable non-bursting
/// `OnDemand` protection guardrail and deterministic `(score desc, job_id asc)`
/// tie-breaking.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerOomCore {
    pub config: OomPolicyConfig,
}

impl WorkerOomCore {
    pub const fn new(config: OomPolicyConfig) -> Self {
        Self { config }
    }

    /// Computes the deterministic tier-weighted eviction score for a candidate.
    pub const fn score_candidate(&self, c: &OomCandidate) -> u64 {
        let excess = c.excess_over_requested_mib();
        // Exhaustive match on runtime for safety hygiene.
        let _runtime_tag = match c.runtime {
            JobRuntime::Rvisor => 0u8,
            JobRuntime::Bare => 1u8,
            JobRuntime::Vivid => 2u8,
        };
        match c.tier {
            JobTier::OnDemand => excess.saturating_mul(self.config.on_demand_excess_weight),
            JobTier::Spot => excess
                .saturating_mul(self.config.spot_excess_weight)
                .saturating_add(
                    c.current_rss_mib
                        .saturating_mul(self.config.spot_base_rss_weight),
                ),
            JobTier::Batch => excess
                .saturating_mul(self.config.batch_excess_weight)
                .saturating_add(
                    c.current_rss_mib
                        .saturating_mul(self.config.batch_base_rss_weight),
                ),
        }
    }

    /// Selects a single eviction victim under memory pressure.
    ///
    /// Returns `None` if `ctx.needed_reclaim_mib == 0` or `ctx.candidates` is empty.
    pub fn select_eviction_victim(&self, ctx: &OomContext) -> Option<OomEvictionDecision> {
        if ctx.needed_reclaim_mib == 0 || ctx.candidates.is_empty() {
            return None;
        }
        let has_unprotected = ctx.has_unprotected_candidate();

        let mut best: Option<(u64, u64, JobId, u64)> = None;
        for c in &ctx.candidates {
            if has_unprotected && c.is_protected_on_demand() {
                continue;
            }
            let score = if has_unprotected {
                self.score_candidate(c)
            } else {
                // Emergency last resort: only protected non-bursting OnDemand jobs exist.
                c.current_rss_mib
            };
            let replace = match best {
                None => true,
                Some((best_score, _, best_id, _)) => {
                    score > best_score || (score == best_score && c.job_id < best_id)
                }
            };
            if replace {
                best = Some((score, c.current_rss_mib, c.job_id, c.current_rss_mib));
            }
        }

        best.map(|(score, _, job_id, reclaim)| OomEvictionDecision {
            job_id,
            score,
            estimated_reclaim_mib: reclaim,
        })
    }

    /// Selects an ordered sequence of eviction victims until at least
    /// `ctx.needed_reclaim_mib` is reclaimed (or no candidates remain).
    pub fn select_eviction_victims(&self, ctx: &OomContext) -> Vec<OomEvictionDecision> {
        if ctx.needed_reclaim_mib == 0 || ctx.candidates.is_empty() {
            return Vec::new();
        }
        let mut remaining = ctx.clone();
        let mut reclaimed = 0u64;
        let mut out = Vec::new();

        while reclaimed < ctx.needed_reclaim_mib && !remaining.candidates.is_empty() {
            remaining.needed_reclaim_mib = ctx.needed_reclaim_mib.saturating_sub(reclaimed);
            let Some(victim) = self.select_eviction_victim(&remaining) else {
                break;
            };
            reclaimed = reclaimed.saturating_add(victim.estimated_reclaim_mib);
            remaining.candidates.retain(|c| c.job_id != victim.job_id);
            out.push(victim);
        }
        out
    }
}
