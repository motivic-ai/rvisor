use rvisor_protocol::JobRuntime;

use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 7;
pub const PRIORITY: u16 = 70;
pub const STAGE_NAME: &str = "vivid";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    check_runtime(ctx.request.runtime, ctx.vivid, ctx.vivid_partial_restore)?;
    check_vivid_view_compat(
        ctx.request.runtime,
        ctx.vivid_cpu_tags,
        ctx.vivid_machine_view_digest,
        ctx.required_vivid_cpu_tag,
        ctx.required_vivid_machine_view_digest,
    )
}

pub(crate) fn check_runtime(
    runtime: JobRuntime,
    vivid: bool,
    vivid_partial_restore: bool,
) -> Result<(), FilterReject> {
    match runtime {
        JobRuntime::Vivid if !vivid => Err(FilterReject::VividUnavailable),
        JobRuntime::Vivid if !vivid_partial_restore => {
            Err(FilterReject::VividLazyMemoryUnavailable)
        }
        JobRuntime::Warden | JobRuntime::Bare | JobRuntime::Vivid => Ok(()),
    }
}

/// Enforce D11 Vivid CPU generation tag matching and fail-closed `machine_view_digest` backstop (`#2156`).
pub(crate) fn check_vivid_view_compat(
    runtime: JobRuntime,
    worker_cpu_tags: &[String],
    worker_view_digest: [u8; 32],
    required_cpu_tag: Option<&str>,
    required_view_digest: Option<[u8; 32]>,
) -> Result<(), FilterReject> {
    if runtime != JobRuntime::Vivid {
        return Ok(());
    }
    if let Some(tag) = required_cpu_tag {
        if worker_cpu_tags.iter().any(|t| t == tag) {
            return Ok(());
        }
        return Err(FilterReject::VividCpuTagMismatch);
    }
    if let Some(digest) = required_view_digest {
        if digest != [0; 32] && worker_view_digest == digest {
            return Ok(());
        }
        return Err(FilterReject::VividMachineViewMismatch);
    }
    Ok(())
}
