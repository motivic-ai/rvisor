//! Built-in stage 4: enforce requested shape class match when non-zero.

use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 4;
pub const PRIORITY: u16 = 40;
pub const STAGE_NAME: &str = "shape_class";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    if ctx.request.shape_class != 0 && ctx.worker.shape_class != ctx.request.shape_class {
        return Err(FilterReject::ShapeClassMismatch);
    }
    Ok(())
}
