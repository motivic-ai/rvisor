#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 3A D2 (`#1636`, `#1669`, `#1571`):
//! per-project time-partitioned Parquet segment writer, ranged reader, catalog
//! GC rooting, retention pruning, and scoped query engine.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ColumnPredicate, CompressionCodec,
    DEFAULT_PARTITION_MS, DatasetKind, ExitedJobRecord, IndexEnvelope, IndexKind, IntEncoding,
    LogChunkRecord, MemoryStore, MetricPointRecord, PARQUET_MAGIC, ParquetSegmentReader,
    QueryScope, SegmentCatalog, SegmentWriteOptions, UsageIntervalRecord, query_app_usage_hourly,
    query_exited_job, query_job_logs, query_job_metrics, query_jobs_by_tags,
};

/// Counting [`BlobStore`] wrapper to verify exact ranged I/O requests and byte counts.
struct CountingStore {
    inner: MemoryStore,
    range_calls: AtomicU64,
    range_bytes: AtomicU64,
    full_get_calls: AtomicU64,
}

impl CountingStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            range_calls: AtomicU64::new(0),
            range_bytes: AtomicU64::new(0),
            full_get_calls: AtomicU64::new(0),
        }
    }

    fn reset_counts(&self) {
        self.range_calls.store(0, Ordering::SeqCst);
        self.range_bytes.store(0, Ordering::SeqCst);
        self.full_get_calls.store(0, Ordering::SeqCst);
    }

    fn range_calls(&self) -> u64 {
        self.range_calls.load(Ordering::SeqCst)
    }

    fn range_bytes(&self) -> u64 {
        self.range_bytes.load(Ordering::SeqCst)
    }

    fn full_get_calls(&self) -> u64 {
        self.full_get_calls.load(Ordering::SeqCst)
    }
}

impl BlobStore for CountingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.full_get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let out = self.inner.get_range(id, offset, len)?;
        self.range_calls.fetch_add(1, Ordering::SeqCst);
        self.range_bytes
            .fetch_add(out.len() as u64, Ordering::SeqCst);
        Ok(out)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

fn tags(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn parquet_roundtrip_all_datasets_and_encoding_combinations() {
    let configs = [
        (IntEncoding::Plain, CompressionCodec::Uncompressed),
        (IntEncoding::Plain, CompressionCodec::Lz4Raw),
        (
            IntEncoding::DeltaBinaryPacked,
            CompressionCodec::Uncompressed,
        ),
        (IntEncoding::DeltaBinaryPacked, CompressionCodec::Lz4Raw),
    ];

    let base_ts = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);

    for (int_encoding, compression) in configs {
        let store = CountingStore::new();
        let opts = SegmentWriteOptions {
            row_group_rows: 16,
            int_encoding,
            compression,
            ..SegmentWriteOptions::default()
        };
        let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();

        let exited = vec![ExitedJobRecord {
            project_id: 10,
            job_id: "job-001".to_owned(),
            env: "prod".to_owned(),
            app_id: "web".to_owned(),
            kind: "sandbox".to_owned(),
            exit_code: 0,
            exit_reason: "exited".to_owned(),
            started_unix_ms: base_ts + 1_000,
            exited_unix_ms: base_ts + 5_000,
            tags_json: r#"{"team":"core"}"#.to_owned(),
        }];
        let logs: Vec<LogChunkRecord> = (0..40)
            .map(|i| LogChunkRecord {
                project_id: 10,
                job_id: "job-001".to_owned(),
                stream: if i % 2 == 0 { 1 } else { 2 },
                seq: i,
                timestamp_unix_ms: base_ts + 1_000 + i * 100,
                payload: format!("line-{i}: hello world\n").into_bytes(),
            })
            .collect();
        let metrics: Vec<MetricPointRecord> = (0..40)
            .map(|i| MetricPointRecord {
                project_id: 10,
                job_id: "job-001".to_owned(),
                timestamp_unix_ms: base_ts + 1_000 + i * 1_000,
                cpu_usage_usec: 100_000 + i * 5_000,
                mem_current_bytes: 64 * 1024 * 1024 + i * 4096,
                mem_limit_bytes: 512 * 1024 * 1024,
            })
            .collect();
        let usage = vec![UsageIntervalRecord {
            project_id: 10,
            env: "prod".to_owned(),
            app_id: "web".to_owned(),
            release_id: "rel-1".to_owned(),
            job_id: "job-001".to_owned(),
            attempt: 1,
            start_unix_ms: base_ts,
            end_unix_ms: base_ts + 60_000,
            alloc_cpu_millis: 2_000,
            alloc_mem_mib: 1_024,
            obs_cpu_usec: 500_000,
            obs_mem_mib_sec: 30_720,
            tags: tags(&[("team", "core")]),
        }];

        let e_entries = catalog.append_exited_jobs(&store, &exited, 1).unwrap();
        let l_entries = catalog.append_log_chunks(&store, &logs, 2).unwrap();
        let m_entries = catalog.append_metric_points(&store, &metrics, 3).unwrap();
        let u_entries = catalog.append_usage_intervals(&store, &usage, 4).unwrap();

        // Verify PAR1 magic and footer length integrity on every written segment blob.
        for entry in e_entries
            .iter()
            .chain(l_entries.iter())
            .chain(m_entries.iter())
            .chain(u_entries.iter())
        {
            let raw = store.get(&entry.blob_id).unwrap();
            assert!(raw.len() >= 12);
            assert_eq!(&raw[..4], &PARQUET_MAGIC);
            assert_eq!(&raw[raw.len() - 4..], &PARQUET_MAGIC);
            let footer_len = u32::from_le_bytes(
                raw[raw.len() - 8..raw.len() - 4]
                    .try_into()
                    .expect("4 bytes"),
            ) as usize;
            assert!(footer_len + 12 <= raw.len());
        }

        let scope = QueryScope::project(10);
        let (found_job, _) = query_exited_job(&catalog, &store, &scope, "job-001", None).unwrap();
        assert_eq!(found_job.unwrap(), exited[0]);

        let (found_logs, _) =
            query_job_logs(&catalog, &store, &scope, "job-001", None, None, None).unwrap();
        assert_eq!(found_logs, logs);

        let (found_metrics, _) =
            query_job_metrics(&catalog, &store, &scope, "job-001", None, None, None).unwrap();
        assert_eq!(found_metrics, metrics);

        let report = query_app_usage_hourly(
            &catalog,
            &store,
            &scope,
            "web",
            base_ts,
            base_ts + DEFAULT_PARTITION_MS,
            &BTreeMap::new(),
            Some("team"),
        )
        .unwrap();
        assert_eq!(report.buckets.len(), 1);
        assert_eq!(report.buckets[0].group_value.as_deref(), Some("core"));
        assert!((report.totals.alloc_cpu_core_sec - 120.0).abs() < 1e-9);
        assert!((report.totals.alloc_mem_gib_sec - 60.0).abs() < 1e-9);
    }
}

#[test]
fn ranged_reader_prunes_row_groups_and_projects_columns() {
    let store = CountingStore::new();
    let opts = SegmentWriteOptions {
        row_group_rows: 100,
        int_encoding: IntEncoding::DeltaBinaryPacked,
        compression: CompressionCodec::Lz4Raw,
        ..SegmentWriteOptions::default()
    };
    let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();
    let base_ts = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);

    // 50 jobs * 200 log lines = 10,000 rows -> 100 row groups (2 row groups per job).
    // Include varied per-line tokens so LZ4 produces a realistic multi-hundred-KiB segment
    // rather than collapsing identical repeated bytes into a tiny body smaller than the footer.
    let mut logs = Vec::with_capacity(10_000);
    for j in 0..50usize {
        let job_id = format!("job-{j:03}");
        for seq in 0..200i64 {
            let mut seed = (j as u64)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add((seq as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9));
            let mut payload = format!("payload for {job_id} line {seq} ").into_bytes();
            for _ in 0..16 {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                payload.extend_from_slice(&seed.to_le_bytes());
            }
            logs.push(LogChunkRecord {
                project_id: 42,
                job_id: job_id.clone(),
                stream: 1,
                seq,
                timestamp_unix_ms: base_ts + seq * 100,
                payload,
            });
        }
    }
    let entries = catalog.append_log_chunks(&store, &logs, 1).unwrap();
    assert_eq!(entries.len(), 1);
    let total_segment_bytes = entries[0].byte_len;
    assert!(total_segment_bytes > 100_000);

    // Query a single job and verify row-group pruning and strictly ranged I/O (zero full gets).
    store.reset_counts();
    let scope = QueryScope::project(42);
    let (res, stats) =
        query_job_logs(&catalog, &store, &scope, "job-025", None, None, None).unwrap();
    assert_eq!(res.len(), 200);
    assert_eq!(
        store.full_get_calls(),
        0,
        "ranged query must never call get()"
    );
    assert!(stats.row_groups_total >= 100);
    assert!(
        stats.row_groups_pruned >= 98,
        "expected >=98 pruned row groups, got {}",
        stats.row_groups_pruned
    );
    assert!(
        stats.bytes_read < total_segment_bytes / 4,
        "expected bytes_read ({}) << total_segment_bytes ({total_segment_bytes})",
        stats.bytes_read
    );
    assert_eq!(stats.range_requests, store.range_calls());
    assert_eq!(stats.bytes_read, store.range_bytes());

    // Direct column projection check: reading only `seq` reads far fewer bytes than reading `payload`.
    let mut r_seq =
        ParquetSegmentReader::open(&store, entries[0].blob_id, total_segment_bytes).unwrap();
    let pred = [ColumnPredicate::BytesEq {
        column: "job_id".to_owned(),
        value: b"job-025".to_vec(),
    }];
    let _ = r_seq.read_projected(&store, &["seq"], &pred).unwrap();
    let seq_bytes = r_seq.stats().bytes_read;

    let mut r_pay =
        ParquetSegmentReader::open(&store, entries[0].blob_id, total_segment_bytes).unwrap();
    let _ = r_pay.read_projected(&store, &["payload"], &pred).unwrap();
    let pay_bytes = r_pay.stats().bytes_read;
    assert!(
        seq_bytes < pay_bytes,
        "projecting only seq ({seq_bytes}B) should read less than payload ({pay_bytes}B)"
    );
}

#[test]
fn issue_1571_scenario_1_hourly_usage_reconciles_with_replays_and_missing_tag_group() {
    let store = CountingStore::new();
    let opts = SegmentWriteOptions {
        row_group_rows: 32,
        ..SegmentWriteOptions::default()
    };
    let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();

    let h0 = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);
    let h1 = h0 + DEFAULT_PARTITION_MS;

    // App "checkout" spanning 2 releases, multiple workers, an untagged job, and a standalone job.
    let batch1 = vec![
        // Release 1, team=payments, hour 0 (60s, 2 cores, 1 GiB)
        UsageIntervalRecord {
            project_id: 99,
            env: "prod".to_owned(),
            app_id: "checkout".to_owned(),
            release_id: "rel-1".to_owned(),
            job_id: "job-a".to_owned(),
            attempt: 1,
            start_unix_ms: h0,
            end_unix_ms: h0 + 60_000,
            alloc_cpu_millis: 2_000,
            alloc_mem_mib: 1_024,
            obs_cpu_usec: 1_500_000,
            obs_mem_mib_sec: 30_720,
            tags: tags(&[("team", "payments"), ("worker", "w1")]),
        },
        // Release 2, team=payments, hour 0 (60s, 1 core, 2 GiB)
        UsageIntervalRecord {
            project_id: 99,
            env: "prod".to_owned(),
            app_id: "checkout".to_owned(),
            release_id: "rel-2".to_owned(),
            job_id: "job-b".to_owned(),
            attempt: 1,
            start_unix_ms: h0 + 120_000,
            end_unix_ms: h0 + 180_000,
            alloc_cpu_millis: 1_000,
            alloc_mem_mib: 2_048,
            obs_cpu_usec: 500_000,
            obs_mem_mib_sec: 61_440,
            tags: tags(&[("team", "payments"), ("worker", "w2")]),
        },
        // Untagged job in checkout, hour 0 (30s, 1 core, 1 GiB) -> must appear in None group!
        UsageIntervalRecord {
            project_id: 99,
            env: "prod".to_owned(),
            app_id: "checkout".to_owned(),
            release_id: "rel-2".to_owned(),
            job_id: "job-untagged".to_owned(),
            attempt: 1,
            start_unix_ms: h0 + 300_000,
            end_unix_ms: h0 + 330_000,
            alloc_cpu_millis: 1_000,
            alloc_mem_mib: 1_024,
            obs_cpu_usec: 250_000,
            obs_mem_mib_sec: 10_240,
            tags: BTreeMap::new(),
        },
        // Hour 1 interval for checkout, team=fraud (60s, 4 cores, 4 GiB)
        UsageIntervalRecord {
            project_id: 99,
            env: "prod".to_owned(),
            app_id: "checkout".to_owned(),
            release_id: "rel-2".to_owned(),
            job_id: "job-c".to_owned(),
            attempt: 2,
            start_unix_ms: h1,
            end_unix_ms: h1 + 60_000,
            alloc_cpu_millis: 4_000,
            alloc_mem_mib: 4_096,
            obs_cpu_usec: 2_000_000,
            obs_mem_mib_sec: 122_880,
            tags: tags(&[("team", "fraud")]),
        },
        // Standalone job (different app_id) must NOT be counted in checkout query.
        UsageIntervalRecord {
            project_id: 99,
            env: "prod".to_owned(),
            app_id: "standalone".to_owned(),
            release_id: "".to_owned(),
            job_id: "job-standalone".to_owned(),
            attempt: 1,
            start_unix_ms: h0,
            end_unix_ms: h0 + 60_000,
            alloc_cpu_millis: 8_000,
            alloc_mem_mib: 8_192,
            obs_cpu_usec: 9_000_000,
            obs_mem_mib_sec: 400_000,
            tags: tags(&[("team", "payments")]),
        },
    ];

    catalog.append_usage_intervals(&store, &batch1, 10).unwrap();
    // Replay the exact same batch a second time into a second segment to verify deduplication!
    catalog.append_usage_intervals(&store, &batch1, 20).unwrap();

    let scope = QueryScope::project(99);
    let report = query_app_usage_hourly(
        &catalog,
        &store,
        &scope,
        "checkout",
        h0,
        h1 + DEFAULT_PARTITION_MS,
        &BTreeMap::new(),
        Some("team"),
    )
    .unwrap();

    // Expected 3 buckets: (h0, None), (h0, Some("payments")), (h1, Some("fraud"))
    assert_eq!(report.buckets.len(), 3);
    assert_eq!(report.totals.interval_count, 4);

    // Total alloc_cpu_core_sec:
    // job-a: 2 * 60 = 120
    // job-b: 1 * 60 = 60
    // job-untagged: 1 * 30 = 30
    // job-c: 4 * 60 = 240
    // Sum = 450.0 (replayed batch NOT double-counted, standalone NOT included!)
    assert!((report.totals.alloc_cpu_core_sec - 450.0).abs() < 1e-9);
    // Total alloc_mem_gib_sec: 60 + 120 + 30 + 240 = 450.0
    assert!((report.totals.alloc_mem_gib_sec - 450.0).abs() < 1e-9);
    // Total obs_cpu_core_sec: 1.5 + 0.5 + 0.25 + 2.0 = 4.25
    assert!((report.totals.obs_cpu_core_sec - 4.25).abs() < 1e-9);

    let missing_bucket = report
        .buckets
        .iter()
        .find(|b| b.hour_start_unix_ms == h0 && b.group_value.is_none())
        .expect("missing-team group must be present");
    assert_eq!(
        missing_bucket.contributing_jobs,
        vec![("job-untagged".to_owned(), 1)]
    );
    assert!((missing_bucket.totals.alloc_cpu_core_sec - 30.0).abs() < 1e-9);

    let payments_bucket = report
        .buckets
        .iter()
        .find(|b| b.hour_start_unix_ms == h0 && b.group_value.as_deref() == Some("payments"))
        .expect("payments group must be present");
    assert_eq!(
        payments_bucket.contributing_jobs,
        vec![("job-a".to_owned(), 1), ("job-b".to_owned(), 1)]
    );
    assert!((payments_bucket.totals.alloc_cpu_core_sec - 180.0).abs() < 1e-9);
}

#[test]
fn issue_1571_scenario_2_multi_tag_pagination_and_dev_only_scope_isolation() {
    let store = CountingStore::new();
    let opts = SegmentWriteOptions {
        row_group_rows: 16,
        ..SegmentWriteOptions::default()
    };
    let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();
    let base_ts = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);

    let mut records = Vec::new();
    // 5 dev jobs and 5 prod jobs sharing team=ml, plus high-cardinality run_id tags.
    for i in 0..5 {
        records.push(UsageIntervalRecord {
            project_id: 77,
            env: "dev".to_owned(),
            app_id: "trainer".to_owned(),
            release_id: "rel-dev".to_owned(),
            job_id: format!("dev-job-{i:02}"),
            attempt: 1,
            start_unix_ms: base_ts + i * 1_000,
            end_unix_ms: base_ts + i * 1_000 + 10_000,
            alloc_cpu_millis: 1_000,
            alloc_mem_mib: 1_024,
            obs_cpu_usec: 100_000,
            obs_mem_mib_sec: 1_024,
            tags: tags(&[("team", "ml"), ("run_id", &format!("run-shared-{i}"))]),
        });
        records.push(UsageIntervalRecord {
            project_id: 77,
            env: "prod".to_owned(),
            app_id: "trainer".to_owned(),
            release_id: "rel-prod".to_owned(),
            job_id: format!("prod-job-{i:02}"),
            attempt: 1,
            start_unix_ms: base_ts + i * 1_000,
            end_unix_ms: base_ts + i * 1_000 + 10_000,
            alloc_cpu_millis: 4_000,
            alloc_mem_mib: 4_096,
            obs_cpu_usec: 900_000,
            obs_mem_mib_sec: 4_096,
            tags: tags(&[("team", "ml"), ("run_id", &format!("run-shared-{i}"))]),
        });
    }
    catalog.append_usage_intervals(&store, &records, 1).unwrap();

    // dev-only scope must NEVER see prod jobs across totals, groups, tag search, or drill-down!
    let dev_scope = QueryScope::project(77).with_allowed_envs(["dev"]);

    let hourly = query_app_usage_hourly(
        &catalog,
        &store,
        &dev_scope,
        "trainer",
        base_ts,
        base_ts + DEFAULT_PARTITION_MS,
        &BTreeMap::new(),
        Some("team"),
    )
    .unwrap();
    assert_eq!(hourly.totals.interval_count, 5);
    assert!((hourly.totals.alloc_cpu_core_sec - 50.0).abs() < 1e-9);
    for b in &hourly.buckets {
        for (jid, _) in &b.contributing_jobs {
            assert!(jid.starts_with("dev-job-"), "prod job leaked: {jid}");
        }
    }

    // Cursor pagination over team=ml with page size 2 under dev_scope -> 3 pages (2 + 2 + 1).
    let filter_team = tags(&[("team", "ml")]);
    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = query_jobs_by_tags(
            &catalog,
            &store,
            &dev_scope,
            base_ts,
            base_ts + DEFAULT_PARTITION_MS,
            &filter_team,
            cursor.as_deref(),
            2,
        )
        .unwrap();
        pages += 1;
        for j in &page.jobs {
            assert_eq!(j.env, "dev", "prod job leaked in tag search");
            collected.push(j.job_id.clone());
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(
        collected,
        vec![
            "dev-job-00",
            "dev-job-01",
            "dev-job-02",
            "dev-job-03",
            "dev-job-04"
        ]
    );

    // High-cardinality multi-tag lookup (`team=ml` + `run_id=run-shared-3`) under dev_scope.
    let filter_run = tags(&[("team", "ml"), ("run_id", "run-shared-3")]);
    let exact = query_jobs_by_tags(
        &catalog,
        &store,
        &dev_scope,
        base_ts,
        base_ts + DEFAULT_PARTITION_MS,
        &filter_run,
        None,
        10,
    )
    .unwrap();
    assert_eq!(exact.jobs.len(), 1);
    assert_eq!(exact.jobs[0].job_id, "dev-job-03");
    assert_eq!(exact.next_cursor, None);
}

#[test]
fn cross_project_isolation_catalog_gc_rooting_and_retention_pruning() {
    let store = CountingStore::new();
    let mut catalog = SegmentCatalog::new();
    let h0 = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);
    let h2 = h0 + 2 * DEFAULT_PARTITION_MS;

    let logs = vec![
        LogChunkRecord {
            project_id: 1,
            job_id: "shared-name".to_owned(),
            stream: 1,
            seq: 0,
            timestamp_unix_ms: h0 + 100,
            payload: b"project-1-old".to_vec(),
        },
        LogChunkRecord {
            project_id: 1,
            job_id: "shared-name".to_owned(),
            stream: 1,
            seq: 1,
            timestamp_unix_ms: h2 + 100,
            payload: b"project-1-new".to_vec(),
        },
        LogChunkRecord {
            project_id: 2,
            job_id: "shared-name".to_owned(),
            stream: 1,
            seq: 0,
            timestamp_unix_ms: h2 + 100,
            payload: b"project-2-secret".to_vec(),
        },
    ];
    catalog.append_log_chunks(&store, &logs, 1).unwrap();

    // Persist catalog and verify IndexEnvelope::parse_refs roots every segment BlobId for GC.
    let catalog_id = catalog.store_to(&store).unwrap();
    let raw_catalog_blob = store.get(&catalog_id).unwrap();
    let (kind, refs) = IndexEnvelope::parse_refs(&raw_catalog_blob).unwrap();
    assert_eq!(kind, IndexKind::Manifest);
    let expected_refs: BTreeSet<BlobId> = catalog.all_segment_blob_ids().into_iter().collect();
    let actual_refs: BTreeSet<BlobId> = refs.into_iter().collect();
    assert_eq!(actual_refs, expected_refs);
    assert_eq!(actual_refs.len(), 3);

    // Reload catalog and verify strict cross-project isolation.
    let mut reloaded = SegmentCatalog::load_from(&store, catalog_id).unwrap();
    assert_eq!(reloaded.partitions(), catalog.partitions());

    let (p1_logs, _) = query_job_logs(
        &reloaded,
        &store,
        &QueryScope::project(1),
        "shared-name",
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(p1_logs.len(), 2);
    assert!(p1_logs.iter().all(|l| l.project_id == 1));

    let (p2_logs, _) = query_job_logs(
        &reloaded,
        &store,
        &QueryScope::project(2),
        "shared-name",
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(p2_logs.len(), 1);
    assert_eq!(p2_logs[0].payload, b"project-2-secret");

    // Prune segments older than h2 -> only the h0 segment is pruned.
    let pruned = reloaded.prune_before(DatasetKind::JobLogs, h2);
    assert_eq!(pruned.len(), 1);
    assert_eq!(reloaded.all_segment_blob_ids().len(), 2);
}
