use super::*;

#[test]
fn conflict_split_coalesce_and_upgrade_downgrade() {
    let mut tbl = LocalLockTable::new();

    // Shared locks from two distinct owners overlap without conflict.
    assert_eq!(tbl.lock(1, LockKind::Shared, 0, 100), LockResult::Acquired);
    assert_eq!(tbl.lock(2, LockKind::Shared, 50, 100), LockResult::Acquired);

    // Exclusive lock by owner 1 conflicts with owner 2 on [50..150).
    assert_eq!(
        tbl.lock(1, LockKind::Exclusive, 40, 20),
        LockResult::Contended
    );
    // Exclusive lock by owner 1 on [0..50) succeeds (no overlap with owner 2).
    assert_eq!(
        tbl.lock(1, LockKind::Exclusive, 0, 50),
        LockResult::Acquired
    );
    assert_eq!(
        tbl.locks_for_owner(1),
        vec![
            ByteRangeLock {
                owner: 1,
                kind: LockKind::Exclusive,
                start: 0,
                len: 50,
            },
            ByteRangeLock {
                owner: 1,
                kind: LockKind::Shared,
                start: 50,
                len: 50,
            },
        ]
    );

    // Owner 2 unlocks [70..90), splitting [50..150) into [50..70) and [90..150).
    assert!(tbl.unlock(2, 70, 20));
    assert_eq!(
        tbl.locks_for_owner(2),
        vec![
            ByteRangeLock {
                owner: 2,
                kind: LockKind::Shared,
                start: 50,
                len: 20,
            },
            ByteRangeLock {
                owner: 2,
                kind: LockKind::Shared,
                start: 90,
                len: 60,
            },
        ]
    );

    // Re-locking [70..90) coalesces owner 2 back into [50..150).
    assert_eq!(tbl.lock(2, LockKind::Shared, 70, 20), LockResult::Acquired);
    assert_eq!(
        tbl.locks_for_owner(2),
        vec![ByteRangeLock {
            owner: 2,
            kind: LockKind::Shared,
            start: 50,
            len: 100,
        }]
    );

    // Unlocking to EOF (len = 0) from offset 100 trims [50..150) to [50..100).
    assert!(tbl.unlock(2, 100, 0));
    assert_eq!(
        tbl.locks_for_owner(2),
        vec![ByteRangeLock {
            owner: 2,
            kind: LockKind::Shared,
            start: 50,
            len: 50,
        }]
    );

    // EOF lock by owner 1 from 100..EOF succeeds.
    assert_eq!(
        tbl.lock(1, LockKind::Exclusive, 100, 0),
        LockResult::Acquired
    );
    assert_eq!(
        tbl.lock(2, LockKind::Shared, 9999, 1),
        LockResult::Contended
    );
}
