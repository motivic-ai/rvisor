//! Non-bypassable built-in placement filter stages (Repo Rule 6).
//!
//! Each filter stage lives in its own file under `src/stages/*.rs`. `build.rs`
//! discovers every stage file, rejects duplicate `STAGE_ID` / `PRIORITY` /
//! `STAGE_NAME` values at compile time, and emits the priority-ordered
//! [`BUILTIN_STAGES`] dispatch table.
//!
//! Native selection and authoritative validation of WebAssembly choices run the same stages.

use rvisor_protocol::{HostArch, HostProbe, JobCreateRequest, JobKind, JobRuntime, JobTier};

use crate::table::WorkerRow;

/// Required host OS page size in bytes for placement eligibility (#18).
pub const REQUIRED_PAGE_SIZE_BYTES: u32 = 4096;

/// Minimum required guest-usable virtual address width on arm64 (#18).
pub const MIN_ARM64_USER_VA_BITS: u8 = 48;

/// Minimum required guest-usable virtual address width on x86-64 (#18).
pub const MIN_X86_64_USER_VA_BITS: u8 = 47;

/// Reason a built-in filter stage rejected a candidate worker.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FilterReject {
    Disconnected,
    Draining,
    LeaseExpired,
    UnsupportedPageSize,
    UnsupportedUserVaBits,
    ShapeClassMismatch,
    ExcludedWorker,
    InvalidRequestTier,
    OnDemandTierExcludesReclaimable,
    RegionPinnedMismatch,
    InsufficientCapacity,
    UnsupportedJobKind,
    UnsupportedRuntime,
    VividUnavailable,
    VividLazyMemoryUnavailable,
    InsufficientGpus,
}

impl FilterReject {
    /// Stable wire/JSON discriminant code for structured decision traces.
    pub const fn code(self) -> u8 {
        match self {
            Self::Disconnected => 1,
            Self::Draining => 2,
            Self::LeaseExpired => 3,
            Self::UnsupportedPageSize => 4,
            Self::UnsupportedUserVaBits => 5,
            Self::ShapeClassMismatch => 6,
            Self::ExcludedWorker => 7,
            Self::InvalidRequestTier => 8,
            Self::OnDemandTierExcludesReclaimable => 9,
            Self::RegionPinnedMismatch => 10,
            Self::InsufficientCapacity => 11,
            Self::UnsupportedJobKind => 12,
            Self::UnsupportedRuntime => 13,
            Self::VividUnavailable => 14,
            Self::VividLazyMemoryUnavailable => 15,
            Self::InsufficientGpus => 16,
        }
    }

    /// Decode from [`Self::code`].
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Disconnected),
            2 => Some(Self::Draining),
            3 => Some(Self::LeaseExpired),
            4 => Some(Self::UnsupportedPageSize),
            5 => Some(Self::UnsupportedUserVaBits),
            6 => Some(Self::ShapeClassMismatch),
            7 => Some(Self::ExcludedWorker),
            8 => Some(Self::InvalidRequestTier),
            9 => Some(Self::OnDemandTierExcludesReclaimable),
            10 => Some(Self::RegionPinnedMismatch),
            11 => Some(Self::InsufficientCapacity),
            12 => Some(Self::UnsupportedJobKind),
            13 => Some(Self::UnsupportedRuntime),
            14 => Some(Self::VividUnavailable),
            15 => Some(Self::VividLazyMemoryUnavailable),
            16 => Some(Self::InsufficientGpus),
            _ => None,
        }
    }

    /// Stable lowercase identifier for structured JSON traces.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Draining => "draining",
            Self::LeaseExpired => "lease_expired",
            Self::UnsupportedPageSize => "unsupported_page_size",
            Self::UnsupportedUserVaBits => "unsupported_user_va_bits",
            Self::ShapeClassMismatch => "shape_class_mismatch",
            Self::ExcludedWorker => "excluded_worker",
            Self::InvalidRequestTier => "invalid_request_tier",
            Self::OnDemandTierExcludesReclaimable => "on_demand_excludes_reclaimable",
            Self::RegionPinnedMismatch => "region_pinned_mismatch",
            Self::InsufficientCapacity => "insufficient_capacity",
            Self::UnsupportedJobKind => "unsupported_job_kind",
            Self::UnsupportedRuntime => "unsupported_runtime",
            Self::VividUnavailable => "vivid_unavailable",
            Self::VividLazyMemoryUnavailable => "vivid_lazy_memory_unavailable",
            Self::InsufficientGpus => "insufficient_gpus",
        }
    }
}

/// Read-only evaluation context passed to each generated built-in filter stage.
#[derive(Copy, Clone, Debug)]
pub struct StageContext<'a> {
    pub worker: &'a WorkerRow,
    pub arch: HostArch,
    pub page_size_bytes: u32,
    pub user_va_bits: u8,
    pub vivid: bool,
    pub vivid_partial_restore: bool,
    pub connected: bool,
    pub lease_expired: bool,
    /// Free slots whose model matches this request.
    pub free_gpus: u16,
    /// Effective free CPU after subtracting this shard's unreflected reservations.
    pub effective_free_cpu_millis: u32,
    /// Effective free memory after subtracting this shard's unreflected reservations.
    pub effective_free_memory_mib: u32,
    pub request: &'a JobCreateRequest,
    pub request_tier: Result<JobTier, ()>,
    pub excluded: bool,
    /// Effective pinned region ID (`0` if unpinned or no target region resolved).
    /// Resolved once from `request.affinity_hint.region_id` or remembered sticky worker locality.
    pub resolved_pinned_region: u16,
}

/// Metadata and function pointer for one generated built-in filter stage.
#[derive(Copy, Clone)]
pub struct StageSpec {
    pub id: u16,
    pub priority: u16,
    pub name: &'static str,
    pub check: fn(&StageContext<'_>) -> Result<(), FilterReject>,
}

/// Minimum required guest-usable VA width for `arch` (#18).
pub const fn min_va_bits_for_arch(arch: HostArch) -> u8 {
    match arch {
        HostArch::Arm64 => MIN_ARM64_USER_VA_BITS,
        HostArch::X86_64 => MIN_X86_64_USER_VA_BITS,
    }
}

/// Evaluate host platform guardrails (`page_size` and `va_width`, #18) for a [`HostProbe`].
pub fn check_host_guardrails(probe: &HostProbe) -> Result<(), FilterReject> {
    if probe.page_size_bytes != REQUIRED_PAGE_SIZE_BYTES {
        return Err(FilterReject::UnsupportedPageSize);
    }
    if probe.user_va_bits < min_va_bits_for_arch(probe.arch) {
        return Err(FilterReject::UnsupportedUserVaBits);
    }
    Ok(())
}

include!(concat!(env!("OUT_DIR"), "/stages_generated.rs"));

pub(crate) use vivid::check_runtime;

pub(crate) const fn supports_runtime(request: &JobCreateRequest) -> bool {
    match request.runtime {
        JobRuntime::Rvisor | JobRuntime::Bare => true,
        JobRuntime::Vivid => matches!(request.kind, JobKind::Sandbox),
    }
}

/// Why no worker may take `request`, whatever the worker's state: a kind or a runtime that
/// nothing places. Exhaustive matches, so a new variant fails to compile until it is handled.
pub const fn unplaceable(request: &JobCreateRequest) -> Option<FilterReject> {
    match request.kind {
        JobKind::Sandbox | JobKind::Function | JobKind::ImageBuild => {}
        JobKind::Workflow => return Some(FilterReject::UnsupportedJobKind),
    }
    if supports_runtime(request) {
        None
    } else {
        Some(FilterReject::UnsupportedRuntime)
    }
}

/// Run every generated non-bypassable built-in stage in priority order plus
/// refusal-exclusion and region-pin invariants.
///
/// Returns `Ok(())` only if ALL stages pass, or `Err(reject)` on the first failure.
pub fn run_builtin_stages(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    if ctx.excluded {
        return Err(FilterReject::ExcludedWorker);
    }
    if let Some(reject) = unplaceable(ctx.request) {
        return Err(reject);
    }
    for stage in &BUILTIN_STAGES {
        (stage.check)(ctx)?;
    }
    if ctx.request.flags.region_pinned()
        && ctx.resolved_pinned_region != 0
        && ctx.worker.region_id != ctx.resolved_pinned_region
    {
        return Err(FilterReject::RegionPinnedMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_builtin_stages_are_strictly_ordered_and_complete() {
        assert_eq!(BUILTIN_STAGES.len(), 8);
        let names: Vec<&str> = BUILTIN_STAGES.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "page_size",
                "va_width",
                "draining",
                "shape_class",
                "job_tier",
                "capacity",
                "vivid",
                "gpu",
            ]
        );
        for pair in BUILTIN_STAGES.windows(2) {
            assert!(
                pair[0].priority < pair[1].priority,
                "stages must be strictly ordered by ascending priority"
            );
            assert_ne!(pair[0].id, pair[1].id);
        }
    }
}
