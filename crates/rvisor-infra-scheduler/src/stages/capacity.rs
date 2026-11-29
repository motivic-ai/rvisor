//! Built-in stage 6: verify sufficient effective free CPU and memory after unreflected reservations.

use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 6;
pub const PRIORITY: u16 = 60;
pub const STAGE_NAME: &str = "capacity";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    if ctx.effective_free_cpu_millis < ctx.request.cpu_millis
        || ctx.effective_free_memory_mib < ctx.request.memory_mib
    {
        return Err(FilterReject::InsufficientCapacity);
    }
    Ok(())
}
