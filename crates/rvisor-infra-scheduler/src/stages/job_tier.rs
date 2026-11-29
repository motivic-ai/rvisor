//! Built-in stage 5: strict job-tier enforcement (`JobTier::OnDemand` NEVER sees reclaimable workers).

use rvisor_protocol::JobTier;

use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 5;
pub const PRIORITY: u16 = 50;
pub const STAGE_NAME: &str = "job_tier";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    let tier = ctx.request_tier.map_err(|()| FilterReject::InvalidRequestTier)?;
    match tier {
        JobTier::OnDemand if ctx.worker.is_reclaimable() => {
            Err(FilterReject::OnDemandTierExcludesReclaimable)
        }
        JobTier::OnDemand | JobTier::Spot | JobTier::Batch => Ok(()),
    }
}
