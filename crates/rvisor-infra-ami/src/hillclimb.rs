//! AMI launch-to-join boot hillclimbing evaluator.
//!
//! Compares a candidate [`AmiManifest`] and its [`BootSummary`] against a baseline image and
//! [`BootStageBudget`] to produce a deterministic [`HillclimbVerdict`] (`Promote`, `Hold`, or
//! `Reject`), per-stage latency deltas, top bottlenecks, and a Markdown summary report.

use std::fmt::{self, Write as _};

use crate::manifest::{
    AmiManifest, AmiManifestError, BootBudgetViolation, BootStage, BootStageBudget, BootSummary,
    StagePercentiles,
};

/// Decision thresholds for [`evaluate_ami_candidate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HillclimbPolicy {
    /// Maximum allowed per-stage p95 regression in milliseconds before rejecting.
    pub max_stage_p95_regression_ms: u64,
    /// Maximum allowed end-to-end total p95 regression in milliseconds before rejecting.
    pub max_total_p95_regression_ms: u64,
    /// Minimum end-to-end total p95 improvement in milliseconds required to recommend `Promote`
    /// over `Hold` when no regressions or budget violations occur.
    pub min_total_p95_improvement_ms: u64,
    /// If `true`, any [`BootStageBudget`] violation on the candidate forces `Reject`.
    pub require_budget_pass: bool,
    /// If `true`, baseline and candidate manifests must match on `arch` and `region`.
    pub require_same_arch_and_region: bool,
}

impl Default for HillclimbPolicy {
    fn default() -> Self {
        Self {
            max_stage_p95_regression_ms: 250,
            max_total_p95_regression_ms: 500,
            min_total_p95_improvement_ms: 100,
            require_budget_pass: true,
            require_same_arch_and_region: true,
        }
    }
}

/// Recommendation produced by [`evaluate_ami_candidate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HillclimbVerdict {
    /// Candidate achieved meaningful boot latency improvement with no regressions or violations.
    Promote,
    /// Candidate is within budget and regression bounds, but total p95 gain is within noise band.
    Hold,
    /// Candidate violated a boot budget or regressed past allowed thresholds.
    Reject,
}

impl HillclimbVerdict {
    /// Stable lowercase identifier for telemetry and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Promote => "promote",
            Self::Hold => "hold",
            Self::Reject => "reject",
        }
    }
}

impl fmt::Display for HillclimbVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Baseline vs. candidate latency comparison for a single [`BootStage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageDelta {
    /// Boot stage being compared.
    pub stage: BootStage,
    /// Baseline 50th percentile latency (ms).
    pub baseline_p50_ms: u64,
    /// Candidate 50th percentile latency (ms).
    pub candidate_p50_ms: u64,
    /// Signed p50 delta (`candidate - baseline`; negative indicates improvement).
    pub delta_p50_ms: i64,
    /// Baseline 95th percentile latency (ms).
    pub baseline_p95_ms: u64,
    /// Candidate 95th percentile latency (ms).
    pub candidate_p95_ms: u64,
    /// Signed p95 delta (`candidate - baseline`; negative indicates improvement).
    pub delta_p95_ms: i64,
    /// `true` if `delta_p95_ms` exceeded [`HillclimbPolicy::max_stage_p95_regression_ms`].
    pub regressed: bool,
}

/// Structured comparison report produced by [`evaluate_ami_candidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HillclimbReport {
    /// Baseline AMI identifier.
    pub baseline_ami_id: String,
    /// Candidate AMI identifier.
    pub candidate_ami_id: String,
    /// Deterministic SHA-256 digest of the baseline [`AmiManifest`].
    pub baseline_digest: [u8; 32],
    /// Deterministic SHA-256 digest of the candidate [`AmiManifest`].
    pub candidate_digest: [u8; 32],
    /// Baseline end-to-end total p50 latency (ms).
    pub baseline_total_p50_ms: u64,
    /// Candidate end-to-end total p50 latency (ms).
    pub candidate_total_p50_ms: u64,
    /// Signed total p50 delta (`candidate - baseline`).
    pub delta_total_p50_ms: i64,
    /// Baseline end-to-end total p95 latency (ms).
    pub baseline_total_p95_ms: u64,
    /// Candidate end-to-end total p95 latency (ms).
    pub candidate_total_p95_ms: u64,
    /// Signed total p95 delta (`candidate - baseline`).
    pub delta_total_p95_ms: i64,
    /// Per-stage latency deltas in canonical boot order.
    pub stage_deltas: Vec<StageDelta>,
    /// Candidate p95 budget violations against the configured [`BootStageBudget`].
    pub budget_violations: Vec<BootBudgetViolation>,
    /// Final hillclimbing recommendation.
    pub verdict: HillclimbVerdict,
    /// Human-readable explanation lines supporting [`Self::verdict`].
    pub reasons: Vec<String>,
}

impl HillclimbReport {
    /// Return up to `limit` slowest candidate stages sorted descending by `candidate_p95_ms`.
    ///
    /// Ties are broken deterministically by canonical boot stage order.
    pub fn top_bottlenecks(&self, limit: usize) -> Vec<(BootStage, u64)> {
        let mut ranked: Vec<(usize, BootStage, u64)> = self
            .stage_deltas
            .iter()
            .enumerate()
            .map(|(idx, delta)| (idx, delta.stage, delta.candidate_p95_ms))
            .collect();
        ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        ranked
            .into_iter()
            .take(limit)
            .map(|(_, stage, p95)| (stage, p95))
            .collect()
    }

    /// Render a GitHub-flavored Markdown comparison table suitable for PR comments or build logs.
    pub fn to_markdown_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "### AMI Hillclimb: `{}` vs `{}` — **{}**",
            self.baseline_ami_id,
            self.candidate_ami_id,
            self.verdict.as_str().to_ascii_uppercase()
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Stage | Baseline p50 (ms) | Candidate p50 (ms) | Delta p50 (ms) | Baseline p95 (ms) | Candidate p95 (ms) | Delta p95 (ms) | Status |"
        );
        let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---|");

        for delta in &self.stage_deltas {
            let status = if delta.regressed { "REGRESSED" } else { "ok" };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {:+} | {} | {} | {:+} | {} |",
                delta.stage,
                delta.baseline_p50_ms,
                delta.candidate_p50_ms,
                delta.delta_p50_ms,
                delta.baseline_p95_ms,
                delta.candidate_p95_ms,
                delta.delta_p95_ms,
                status
            );
        }

        let _ = writeln!(
            out,
            "| `total` | {} | {} | {:+} | {} | {} | {:+} | {} |",
            self.baseline_total_p50_ms,
            self.candidate_total_p50_ms,
            self.delta_total_p50_ms,
            self.baseline_total_p95_ms,
            self.candidate_total_p95_ms,
            self.delta_total_p95_ms,
            self.verdict
        );

        if !self.reasons.is_empty() {
            let _ = writeln!(out);
            for reason in &self.reasons {
                let _ = writeln!(out, "- {reason}");
            }
        }

        out
    }
}

/// Validation or precondition error returned by [`evaluate_ami_candidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HillclimbError {
    /// Baseline manifest failed [`AmiManifest::validate`].
    InvalidBaselineManifest(AmiManifestError),
    /// Candidate manifest failed [`AmiManifest::validate`].
    InvalidCandidateManifest(AmiManifestError),
    /// Baseline and candidate targeted different architectures when policy required equality.
    ArchMismatch { baseline: String, candidate: String },
    /// Baseline and candidate targeted different regions when policy required equality.
    RegionMismatch { baseline: String, candidate: String },
    /// Baseline [`BootSummary`] reported `sample_count == 0`.
    EmptyBaselineSummary,
    /// Candidate [`BootSummary`] reported `sample_count == 0`.
    EmptyCandidateSummary,
}

impl fmt::Display for HillclimbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBaselineManifest(err) => {
                write!(f, "invalid baseline AMI manifest: {err}")
            }
            Self::InvalidCandidateManifest(err) => {
                write!(f, "invalid candidate AMI manifest: {err}")
            }
            Self::ArchMismatch {
                baseline,
                candidate,
            } => write!(
                f,
                "AMI architecture mismatch: baseline '{baseline}' vs candidate '{candidate}'"
            ),
            Self::RegionMismatch {
                baseline,
                candidate,
            } => write!(
                f,
                "AMI region mismatch: baseline '{baseline}' vs candidate '{candidate}'"
            ),
            Self::EmptyBaselineSummary => {
                f.write_str("baseline boot summary must have at least one sample")
            }
            Self::EmptyCandidateSummary => {
                f.write_str("candidate boot summary must have at least one sample")
            }
        }
    }
}

impl std::error::Error for HillclimbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidBaselineManifest(err) | Self::InvalidCandidateManifest(err) => Some(err),
            _ => None,
        }
    }
}

/// Evaluate a candidate AMI's launch-to-join boot telemetry against a baseline AMI and budget.
pub fn evaluate_ami_candidate(
    baseline_manifest: &AmiManifest,
    baseline_summary: &BootSummary,
    candidate_manifest: &AmiManifest,
    candidate_summary: &BootSummary,
    budget: &BootStageBudget,
    policy: &HillclimbPolicy,
) -> Result<HillclimbReport, HillclimbError> {
    baseline_manifest
        .validate()
        .map_err(HillclimbError::InvalidBaselineManifest)?;
    candidate_manifest
        .validate()
        .map_err(HillclimbError::InvalidCandidateManifest)?;

    if policy.require_same_arch_and_region {
        if baseline_manifest.arch != candidate_manifest.arch {
            return Err(HillclimbError::ArchMismatch {
                baseline: baseline_manifest.arch.clone(),
                candidate: candidate_manifest.arch.clone(),
            });
        }
        if baseline_manifest.region != candidate_manifest.region {
            return Err(HillclimbError::RegionMismatch {
                baseline: baseline_manifest.region.clone(),
                candidate: candidate_manifest.region.clone(),
            });
        }
    }

    if baseline_summary.sample_count == 0 {
        return Err(HillclimbError::EmptyBaselineSummary);
    }
    if candidate_summary.sample_count == 0 {
        return Err(HillclimbError::EmptyCandidateSummary);
    }

    let budget_violations = match candidate_summary.check_p95_budget(budget) {
        Ok(()) => Vec::new(),
        Err(violations) => violations,
    };

    let stage_pairs: [(BootStage, StagePercentiles, StagePercentiles); 6] = [
        (
            BootStage::InstanceLaunch,
            baseline_summary.instance_launch,
            candidate_summary.instance_launch,
        ),
        (
            BootStage::KernelBoot,
            baseline_summary.kernel_boot,
            candidate_summary.kernel_boot,
        ),
        (
            BootStage::InitToWorker,
            baseline_summary.init_to_worker,
            candidate_summary.init_to_worker,
        ),
        (
            BootStage::SvidAttest,
            baseline_summary.svid_attest,
            candidate_summary.svid_attest,
        ),
        (
            BootStage::HelloJoin,
            baseline_summary.hello_join,
            candidate_summary.hello_join,
        ),
        (
            BootStage::FirstJobReady,
            baseline_summary.first_job_ready,
            candidate_summary.first_job_ready,
        ),
    ];

    let mut stage_deltas = Vec::with_capacity(stage_pairs.len());
    let mut reasons = Vec::new();

    if policy.require_budget_pass {
        for violation in &budget_violations {
            reasons.push(violation.to_string());
        }
    }

    for (stage, base, cand) in stage_pairs {
        let delta_p50_ms = saturating_delta_i64(cand.p50_ms, base.p50_ms);
        let delta_p95_ms = saturating_delta_i64(cand.p95_ms, base.p95_ms);
        let regressed =
            delta_p95_ms > 0 && delta_p95_ms.unsigned_abs() > policy.max_stage_p95_regression_ms;
        if regressed {
            reasons.push(format!(
                "stage '{stage}' p95 regressed by {:+} ms (limit +{} ms)",
                delta_p95_ms, policy.max_stage_p95_regression_ms
            ));
        }
        stage_deltas.push(StageDelta {
            stage,
            baseline_p50_ms: base.p50_ms,
            candidate_p50_ms: cand.p50_ms,
            delta_p50_ms,
            baseline_p95_ms: base.p95_ms,
            candidate_p95_ms: cand.p95_ms,
            delta_p95_ms,
            regressed,
        });
    }

    let delta_total_p50_ms = saturating_delta_i64(
        candidate_summary.total.p50_ms,
        baseline_summary.total.p50_ms,
    );
    let delta_total_p95_ms = saturating_delta_i64(
        candidate_summary.total.p95_ms,
        baseline_summary.total.p95_ms,
    );

    if delta_total_p95_ms > 0
        && delta_total_p95_ms.unsigned_abs() > policy.max_total_p95_regression_ms
    {
        reasons.push(format!(
            "total p95 regressed by {:+} ms (limit +{} ms)",
            delta_total_p95_ms, policy.max_total_p95_regression_ms
        ));
    }

    let verdict = if !reasons.is_empty() {
        HillclimbVerdict::Reject
    } else if delta_total_p95_ms <= 0
        && delta_total_p95_ms.unsigned_abs() >= policy.min_total_p95_improvement_ms
    {
        reasons.push(format!(
            "total p95 improved by {} ms (threshold {} ms) with no regressions or budget violations",
            delta_total_p95_ms.unsigned_abs(),
            policy.min_total_p95_improvement_ms
        ));
        HillclimbVerdict::Promote
    } else {
        reasons.push(format!(
            "total p95 delta {:+} ms is within noise band (requires >= {} ms improvement to promote)",
            delta_total_p95_ms, policy.min_total_p95_improvement_ms
        ));
        HillclimbVerdict::Hold
    };

    Ok(HillclimbReport {
        baseline_ami_id: baseline_manifest.ami_id.clone(),
        candidate_ami_id: candidate_manifest.ami_id.clone(),
        baseline_digest: baseline_manifest.manifest_digest(),
        candidate_digest: candidate_manifest.manifest_digest(),
        baseline_total_p50_ms: baseline_summary.total.p50_ms,
        candidate_total_p50_ms: candidate_summary.total.p50_ms,
        delta_total_p50_ms,
        baseline_total_p95_ms: baseline_summary.total.p95_ms,
        candidate_total_p95_ms: candidate_summary.total.p95_ms,
        delta_total_p95_ms,
        stage_deltas,
        budget_violations,
        verdict,
        reasons,
    })
}

fn saturating_delta_i64(candidate: u64, baseline: u64) -> i64 {
    let diff = i128::from(candidate) - i128::from(baseline);
    if diff > i128::from(i64::MAX) {
        i64::MAX
    } else if diff < i128::from(i64::MIN) {
        i64::MIN
    } else {
        diff as i64
    }
}
