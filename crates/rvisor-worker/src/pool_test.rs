use super::*;

#[test]
fn disabled_pool_returns_none_and_spawns_nothing() {
    let pool = WardenPool::disabled();
    assert_eq!(pool.target_size(), 0);
    assert_eq!(pool.ready_count(), 0);
    assert!(pool.try_acquire().is_none());
    assert_eq!(pool.stats(), (0, 0, 0));
}

#[test]
fn incarnation_nonce_is_distinct_across_pools_on_same_pid() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..32 {
        let n = next_incarnation_nonce();
        assert!(
            seen.insert(n),
            "expected unique incarnation nonce per pool start to avoid PID-reuse filename collisions"
        );
    }
}
