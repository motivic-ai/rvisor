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

#[test]
fn accepts_only_if_enough_matching_slots_are_free() {
    assert_eq!(gpu::check_count(0, 0), Ok(()));
    assert_eq!(gpu::check_count(2, 2), Ok(()));
    assert_eq!(gpu::check_count(2, 1), Err(FilterReject::InsufficientGpus));
}
