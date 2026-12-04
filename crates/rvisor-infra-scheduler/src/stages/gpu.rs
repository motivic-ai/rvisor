use crate::stages::{FilterReject, StageContext};

pub const STAGE_ID: u16 = 8;
pub const PRIORITY: u16 = 80;
pub const STAGE_NAME: &str = "gpu";

pub fn check(ctx: &StageContext<'_>) -> Result<(), FilterReject> {
    check_count(ctx.request.gpu_count, ctx.free_gpus)
}

fn check_count(requested: u16, free: u16) -> Result<(), FilterReject> {
    if requested > free {
        return Err(FilterReject::InsufficientGpus);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_if_enough_matching_slots_are_free() {
        assert_eq!(check_count(0, 0), Ok(()));
        assert_eq!(check_count(2, 2), Ok(()));
        assert_eq!(check_count(2, 1), Err(FilterReject::InsufficientGpus));
    }
}
