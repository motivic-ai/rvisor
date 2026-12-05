use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_blob::MemoryStore;
use rvisor_blob::segment::{ExitedJobRecord, UsageIntervalRecord};

use super::*;

#[test]
fn outbox_enforces_entry_and_byte_caps_under_flood() {
    let outbox = HistoryOutbox::new(HistoryOutboxConfig {
        max_entries: 8,
        max_bytes: 2_048,
        overflow_policy: OutboxOverflowPolicy::DropOldest,
    });

    for i in 0..500u64 {
        let _ = outbox.push_exited_job(ExitedJobRecord {
            project_id: 1,
            job_id: format!("job-{i:04}"),
            env: "prod".to_owned(),
            app_id: "app-a".to_owned(),
            kind: "sandbox".to_owned(),
            exit_code: 0,
            exit_reason: "normal".to_owned(),
            started_unix_ms: 1_000 + i as i64,
            exited_unix_ms: 2_000 + i as i64,
            tags_json: "{}".to_owned(),
        });
        let st = outbox.stats();
        assert!(st.queued_entries <= 8);
        assert!(st.queued_bytes <= 2_048);
    }

    let st = outbox.stats();
    assert_eq!(st.queued_entries, 8);
    assert!(st.dropped_entries >= 492);
    let batch = outbox.drain_batch();
    assert_eq!(batch.exited_jobs.len(), 8);
    assert_eq!(batch.exited_jobs.last().unwrap().job_id, "job-0499");
    assert_eq!(outbox.stats().queued_entries, 0);
    assert_eq!(outbox.stats().queued_bytes, 0);
}

#[test]
fn history_store_flushes_parquet_and_enforces_project_isolation() {
    let store = HistoryStore::new(
        Arc::new(MemoryStore::new()),
        None,
        HistoryStoreConfig {
            hot_cache_capacity: 2,
            hot_cache_ttl_ms: 60_000,
            ..HistoryStoreConfig::default()
        },
    )
    .expect("history store");

    let mut tags_a = BTreeMap::new();
    tags_a.insert("team".to_owned(), "ml".to_owned());
    let mut tags_b = BTreeMap::new();
    tags_b.insert("team".to_owned(), "web".to_owned());

    // Project 1: 3 usage intervals (hot cache capacity = 2 -> oldest evicted to cold Parquet only!)
    for i in 0..3i64 {
        store.record_usage_interval(UsageIntervalRecord {
            project_id: 1,
            env: "prod".to_owned(),
            app_id: "trainer".to_owned(),
            release_id: "rel-1".to_owned(),
            job_id: format!("job-p1-{i}"),
            attempt: 1,
            start_unix_ms: 3_600_000 + i * 10_000,
            end_unix_ms: 3_600_000 + (i + 1) * 10_000,
            alloc_cpu_millis: 1_000,
            alloc_mem_mib: 1_024,
            obs_cpu_usec: 500_000,
            obs_mem_mib_sec: 512,
            tags: tags_a.clone(),
        });
    }

    // Project 2: separate tenant data must never leak into Project 1 queries.
    store.record_usage_interval(UsageIntervalRecord {
        project_id: 2,
        env: "prod".to_owned(),
        app_id: "trainer".to_owned(),
        release_id: "rel-1".to_owned(),
        job_id: "job-p2-0".to_owned(),
        attempt: 1,
        start_unix_ms: 3_600_000,
        end_unix_ms: 3_610_000,
        alloc_cpu_millis: 8_000,
        alloc_mem_mib: 8_192,
        obs_cpu_usec: 4_000_000,
        obs_mem_mib_sec: 4_096,
        tags: tags_b,
    });

    let report = store.flush(3_700_000).expect("flush");
    assert_eq!(report.usage_intervals_flushed, 4);
    assert!(report.segments_written >= 2);
    assert!(report.catalog_blob_id.is_some());

    let mut q = UsageQuery::for_project(1, 3_600_000, 3_700_000);
    q.app_id = Some("trainer".to_owned());
    q.tag_filters.insert("team".to_owned(), "ml".to_owned());

    let res = store.query_usage(&q, 3_700_000).expect("query usage");
    assert_eq!(res.project_id, 1);
    assert_eq!(res.totals.interval_count, 3);
    assert!((res.totals.alloc_cpu_core_sec - 30.0).abs() < 1e-6);
    assert!(res.parquet_segments_read >= 1);

    // Project 2's tag does not appear in Project 1.
    let mut q_wrong = UsageQuery::for_project(1, 3_600_000, 3_700_000);
    q_wrong
        .tag_filters
        .insert("team".to_owned(), "web".to_owned());
    let empty = store.query_usage(&q_wrong, 3_700_000).expect("query wrong");
    assert_eq!(empty.totals.interval_count, 0);
}
