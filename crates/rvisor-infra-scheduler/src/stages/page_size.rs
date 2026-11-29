//! Built-in stage 1: require 4096-byte host OS page size (#18).

use crate::stages::{FilterReject, REQUIRED_PAGE_SIZE_BYTES, StageContext};

pub const STAGE_ID: u16 = 1;
pub const PRIORITY: u16 = 10;
pub const STAGE_NAME: &str = "page_size";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    if ctx.page_size_bytes != REQUIRED_PAGE_SIZE_BYTES {
        return Err(FilterReject::UnsupportedPageSize);
    }
    Ok(())
}
