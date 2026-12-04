use super::*;

#[test]
fn worker_read_timeout_outlasts_worker_budget() {
    let worker_budget = |ms| Duration::from_millis(ms) + Duration::from_secs(6);
    assert!(worker_read_timeout(1, Duration::ZERO) > worker_budget(1));
    assert_eq!(
        worker_read_timeout(60_000, Duration::from_secs(5)),
        Duration::from_secs(75)
    );
    assert_eq!(
        worker_read_timeout(MAX_EXEC_TIMEOUT_MS, Duration::from_secs(5)),
        Duration::from_secs(3_615)
    );
    assert_eq!(worker_read_timeout(u64::MAX, Duration::MAX), Duration::MAX);
}
