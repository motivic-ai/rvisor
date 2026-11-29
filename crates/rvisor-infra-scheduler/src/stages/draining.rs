//! Built-in stage 3: exclude disconnected, draining/cordoned, and lease-expired workers.

use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 3;
pub const PRIORITY: u16 = 30;
pub const STAGE_NAME: &str = "draining";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    if !ctx.connected {
        return Err(FilterReject::Disconnected);
    }
    if ctx.worker.is_draining() {
        return Err(FilterReject::Draining);
    }
    if ctx.lease_expired {
        return Err(FilterReject::LeaseExpired);
    }
    Ok(())
}
