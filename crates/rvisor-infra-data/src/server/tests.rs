use super::*;

#[test]
fn leadership_transfer_budget_is_monotonic_and_leaves_shutdown_slack() {
    assert_eq!(leadership_transfer_budget(None), Duration::from_millis(500));
    assert_eq!(
        leadership_transfer_budget(Some(Duration::ZERO)),
        Duration::ZERO
    );

    let mut prev = Duration::ZERO;
    for ms in 0..=1_000u64 {
        let rem = Duration::from_millis(ms);
        let b = leadership_transfer_budget(Some(rem));
        assert!(
            b >= prev,
            "budget decreased at rem={ms}ms: prev={prev:?}, cur={b:?}"
        );
        assert!(b <= Duration::from_millis(500));
        if ms > 0 {
            assert!(b < rem, "budget {b:?} must leave slack below rem={rem:?}");
        }
        prev = b;
    }
    // Smooth across the 100 ms slack boundary (no cliff).
    assert_eq!(
        leadership_transfer_budget(Some(Duration::from_millis(100))),
        Duration::from_millis(50)
    );
    assert_eq!(
        leadership_transfer_budget(Some(Duration::from_millis(101))),
        Duration::from_micros(50_500)
    );
    assert_eq!(
        leadership_transfer_budget(Some(Duration::from_millis(600))),
        Duration::from_millis(500)
    );
}
