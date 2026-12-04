use super::*;

#[test]
fn a_fenced_session_is_labelled_with_its_job_id_text_and_epoch() {
    let mut table = SessionTable::new();
    let (sid, ttl_ms, exp) = table.reserve(60_000, 1_000);
    table.insert_fenced(sid, ttl_ms, exp, JobId::new(1, 7), at_epoch(3));
    assert_eq!(table.sessions[&sid].label, "job-000g000000000007:epoch:3");
}

fn at_epoch(epoch: u64) -> JobFence {
    JobFence {
        incarnation: 1,
        epoch,
    }
}

#[test]
fn a_fence_rises_by_incarnation_first_and_never_falls() {
    let mut table = SessionTable::new();
    let job = JobId::new(1, 7);
    assert!(table.raise_fence(job, at_epoch(9), 12));
    assert!(!table.raise_fence(job, at_epoch(9), 15));
    assert!(!table.raise_fence(job, at_epoch(8), 20));
    assert_eq!(table.fence_raised_at(job), 12);
    let next = JobFence {
        incarnation: 2,
        epoch: 1,
    };
    assert!(table.raise_fence(job, next, 25));
    assert!(!table.raise_fence(job, at_epoch(10), 30));
    assert_eq!(table.fence_raised_at(job), 25);
    assert_eq!(table.highest_fence(job), Some(next));
    assert_eq!(table.highest_fence(JobId::new(1, 8)), None);
}

#[test]
fn revoked_sessions_table_is_fifo_bounded_and_evicted_entries_fail_closed() {
    let mut table = SessionTable::new();
    let job = JobId::new(1, 7);
    let overflow = 64usize;
    let total = MAX_REVOKED_SESSIONS + overflow;
    let now_ms = 1_000;

    let mut revoked_ids = Vec::with_capacity(total);
    for i in 0..total {
        let epoch = (i as u64) + 1;
        let (sid, ttl_ms, exp) = table.reserve(60_000, now_ms);
        table.insert_fenced(sid, ttl_ms, exp, job, at_epoch(epoch));
        let _ = table.revoke_superseded_sessions(job, at_epoch(epoch + 1));
        revoked_ids.push(sid);
    }

    assert_eq!(table.revoked_sessions.len(), MAX_REVOKED_SESSIONS);
    assert_eq!(table.revoked_sessions_order.len(), MAX_REVOKED_SESSIONS);

    // Oldest `overflow` revoked sessions were evicted FIFO and still fail closed with NotFound.
    for &evicted_sid in &revoked_ids[..overflow] {
        assert!(!table.is_revoked(evicted_sid));
        assert!(matches!(
            table.validate_active_session(evicted_sid, now_ms),
            Err(DataError::NotFound(_))
        ));
        assert!(matches!(
            table.attach_ephemeral(evicted_sid, 999, now_ms),
            Err(DataError::NotFound(_))
        ));
    }

    // Most recent `MAX_REVOKED_SESSIONS` revoked sessions remain tracked as FencingTokenStale.
    for &retained_sid in &[
        revoked_ids[overflow],
        revoked_ids[total / 2],
        revoked_ids[total - 1],
    ] {
        assert!(table.is_revoked(retained_sid));
        assert!(matches!(
            table.validate_active_session(retained_sid, now_ms),
            Err(DataError::FencingTokenStale(_))
        ));
        assert!(matches!(
            table.attach_ephemeral(retained_sid, 999, now_ms),
            Err(DataError::FencingTokenStale(_))
        ));
    }
}
