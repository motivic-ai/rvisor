use rvisor_protocol::JobRuntime;

use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 7;
pub const PRIORITY: u16 = 70;
pub const STAGE_NAME: &str = "vivid";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    check_runtime(ctx.request.runtime, ctx.vivid, ctx.vivid_partial_restore)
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
        JobRuntime::Rvisor | JobRuntime::Bare | JobRuntime::Vivid => Ok(()),
    }
}
