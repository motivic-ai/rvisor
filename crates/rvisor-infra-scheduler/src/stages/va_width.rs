//! Built-in stage 2: enforce guest VA ceiling compatibility (#18).

use crate::stages::{FilterReject, StageContext, min_va_bits_for_arch};

pub const STAGE_ID: u16 = 2;
pub const PRIORITY: u16 = 20;
pub const STAGE_NAME: &str = "va_width";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    if ctx.user_va_bits < min_va_bits_for_arch(ctx.arch) {
        return Err(FilterReject::UnsupportedUserVaBits);
    }
    Ok(())
}
