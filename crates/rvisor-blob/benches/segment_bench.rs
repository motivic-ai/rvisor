#![forbid(unsafe_code)]

//! Comparative benchmark for Wave 3A D2 Parquet history segments (`#1636`, `#1669`, `#1571`).
//!
//! Compares `Plain` vs `DeltaBinaryPacked` and `Uncompressed` vs `Lz4Raw` across:
//! 1. Numeric metric series (100k points across 50 jobs)
//! 2. Representative job logs (50k log lines)
//! 3. App + multi-tag usage queries (`#1571` Query 1 & Query 2 across 50k intervals / 500 jobs)

use std::collections::BTreeMap;
use std::time::Instant;

use rvisor_blob::{
    CompressionCodec, DEFAULT_PARTITION_MS, IntEncoding, LogChunkRecord, MemoryStore,
    MetricPointRecord, ParquetSegmentReader, QueryScope, SegmentCatalog, SegmentWriteOptions,
    UsageIntervalRecord, query_app_usage_hourly, query_job_logs, query_job_metrics,
    query_jobs_by_tags,
};

fn main() {
    println!("=== rvisor-blob Wave 3A D2 Parquet Segment Benchmark ===");
    bench_metric_series();
    bench_job_logs();
    bench_usage_queries();
}

fn bench_metric_series() {
    const NUM_JOBS: usize = 50;
    const POINTS_PER_JOB: usize = 2_000;
    const TOTAL_POINTS: usize = NUM_JOBS * POINTS_PER_JOB;

    let base_ts = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);
    let mut points = Vec::with_capacity(TOTAL_POINTS);
    for j in 0..NUM_JOBS {
        let job_id = format!("metric-job-{j:03}");
        let mut cpu = 100_000i64;
        let mut mem = 128 * 1024 * 1024i64;
        for p in 0..POINTS_PER_JOB {
            cpu += 1_000 + ((p * 37 + j * 13) % 500) as i64;
            mem += (((p + j) % 9) as i64 - 4) * 4096;
            points.push(MetricPointRecord {
                project_id: 1,
                job_id: job_id.clone(),
                timestamp_unix_ms: base_ts + (p as i64) * 1_000,
                cpu_usage_usec: cpu,
                mem_current_bytes: mem,
                mem_limit_bytes: 512 * 1024 * 1024,
            });
        }
    }
    // Raw logical size: 4 * 8 bytes (i64) + 14 bytes (job_id) + 8 bytes (project_id) = 54 bytes/row
    let raw_logical_bytes = TOTAL_POINTS * 54;

    println!(
        "\n[1] Metric Series ({TOTAL_POINTS} points across {NUM_JOBS} jobs, ~{:.2} MiB raw)",
        raw_logical_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "{:<20} {:<14} {:>10} {:>8} {:>10} {:>10} {:>10} {:>10}",
        "int_encoding",
        "compression",
        "bytes",
        "ratio",
        "enc_ms",
        "enc_MB/s",
        "dec_ms",
        "q1job_ms/B"
    );

    let configs = [
        (IntEncoding::Plain, CompressionCodec::Uncompressed),
        (IntEncoding::Plain, CompressionCodec::Lz4Raw),
        (
            IntEncoding::DeltaBinaryPacked,
            CompressionCodec::Uncompressed,
        ),
        (IntEncoding::DeltaBinaryPacked, CompressionCodec::Lz4Raw),
    ];

    let scope = QueryScope::project(1);
    for (enc, comp) in configs {
        let store = MemoryStore::new();
        let opts = SegmentWriteOptions {
            row_group_rows: 2_000,
            int_encoding: enc,
            compression: comp,
            ..SegmentWriteOptions::default()
        };
        let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();

        let t0 = Instant::now();
        let entries = catalog.append_metric_points(&store, &points, 1).unwrap();
        let enc_s = t0.elapsed().as_secs_f64();
        let seg_bytes: u64 = entries.iter().map(|e| e.byte_len).sum();
        let ratio = raw_logical_bytes as f64 / seg_bytes.max(1) as f64;
        let mb_s = (raw_logical_bytes as f64 / (1024.0 * 1024.0)) / enc_s.max(1e-9);

        // Full decode of all columns
        let t1 = Instant::now();
        let mut decoded_rows = 0usize;
        for entry in &entries {
            let mut reader =
                ParquetSegmentReader::open(&store, entry.blob_id, entry.byte_len).unwrap();
            let batches = reader
                .read_projected(
                    &store,
                    &[
                        "project_id",
                        "job_id",
                        "timestamp_unix_ms",
                        "cpu_usage_usec",
                        "mem_current_bytes",
                        "mem_limit_bytes",
                    ],
                    &[],
                )
                .unwrap();
            decoded_rows += batches.iter().map(|b| b.num_rows).sum::<usize>();
        }
        let dec_ms = t1.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(decoded_rows, TOTAL_POINTS);

        // Ranged single-job query
        let t2 = Instant::now();
        let (rows, qstats) =
            query_job_metrics(&catalog, &store, &scope, "metric-job-025", None, None, None)
                .unwrap();
        let q_ms = t2.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(rows.len(), POINTS_PER_JOB);

        println!(
            "{:<20} {:<14} {:>10} {:>7.2}x {:>9.2} {:>10.1} {:>9.2} {:>5.2}ms/{}B",
            format!("{enc:?}"),
            format!("{comp:?}"),
            seg_bytes,
            ratio,
            enc_s * 1_000.0,
            mb_s,
            dec_ms,
            q_ms,
            qstats.bytes_read
        );
    }
}

fn bench_job_logs() {
    const NUM_JOBS: usize = 50;
    const LINES_PER_JOB: usize = 1_000;
    const TOTAL_LINES: usize = NUM_JOBS * LINES_PER_JOB;

    let base_ts = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);
    let mut logs = Vec::with_capacity(TOTAL_LINES);
    let mut raw_bytes = 0usize;
    for j in 0..NUM_JOBS {
        let job_id = format!("log-job-{j:03}");
        for seq in 0..LINES_PER_JOB {
            let line = format!(
                "2026-12-05T01:00:{:02}.{:03}Z INFO worker=w{:02} job={job_id} req_id=r{seq:05} status=200 latency_ms={}\n",
                seq % 60,
                (seq * 7) % 1000,
                j % 8,
                5 + (seq % 40)
            );
            raw_bytes += line.len() + job_id.len() + 32;
            logs.push(LogChunkRecord {
                project_id: 2,
                job_id: job_id.clone(),
                stream: 1,
                seq: seq as i64,
                timestamp_unix_ms: base_ts + (seq as i64) * 50,
                payload: line.into_bytes(),
            });
        }
    }

    println!(
        "\n[2] Job Logs ({TOTAL_LINES} lines across {NUM_JOBS} jobs, ~{:.2} MiB raw)",
        raw_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "{:<20} {:<14} {:>10} {:>8} {:>10} {:>12} {:>10}",
        "int_encoding", "compression", "bytes", "ratio", "enc_ms", "q1job_ms", "q_bytes"
    );

    let configs = [
        (IntEncoding::Plain, CompressionCodec::Uncompressed),
        (IntEncoding::Plain, CompressionCodec::Lz4Raw),
        (
            IntEncoding::DeltaBinaryPacked,
            CompressionCodec::Uncompressed,
        ),
        (IntEncoding::DeltaBinaryPacked, CompressionCodec::Lz4Raw),
    ];
    let scope = QueryScope::project(2);

    for (enc, comp) in configs {
        let store = MemoryStore::new();
        let opts = SegmentWriteOptions {
            row_group_rows: 1_000,
            int_encoding: enc,
            compression: comp,
            ..SegmentWriteOptions::default()
        };
        let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();

        let t0 = Instant::now();
        let entries = catalog.append_log_chunks(&store, &logs, 1).unwrap();
        let enc_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let seg_bytes: u64 = entries.iter().map(|e| e.byte_len).sum();
        let ratio = raw_bytes as f64 / seg_bytes.max(1) as f64;

        let t1 = Instant::now();
        let (rows, qstats) =
            query_job_logs(&catalog, &store, &scope, "log-job-025", None, None, None).unwrap();
        let q_ms = t1.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(rows.len(), LINES_PER_JOB);

        println!(
            "{:<20} {:<14} {:>10} {:>7.2}x {:>9.2} {:>11.2} {:>10}",
            format!("{enc:?}"),
            format!("{comp:?}"),
            seg_bytes,
            ratio,
            enc_ms,
            q_ms,
            qstats.bytes_read
        );
    }
}

fn bench_usage_queries() {
    const NUM_JOBS: usize = 500;
    const INTERVALS_PER_JOB: usize = 100;
    const TOTAL_INTERVALS: usize = NUM_JOBS * INTERVALS_PER_JOB;

    let base_ts = 1_700_000_000_000i64 - (1_700_000_000_000i64 % DEFAULT_PARTITION_MS);
    let teams = ["payments", "search", "ml", "infra", "growth"];
    let apps = ["api", "worker", "checkout", "indexer", "trainer"];
    let envs = ["dev", "prod"];

    let mut intervals = Vec::with_capacity(TOTAL_INTERVALS);
    for j in 0..NUM_JOBS {
        let app_id = apps[j % apps.len()].to_owned();
        let env = envs[j % envs.len()].to_owned();
        let job_id = format!("usage-job-{j:04}");
        let mut tags = BTreeMap::new();
        tags.insert("team".to_owned(), teams[j % teams.len()].to_owned());
        tags.insert("run_id".to_owned(), format!("run-{j:04}"));

        for k in 0..INTERVALS_PER_JOB {
            let start = base_ts + (k as i64) * 30_000;
            intervals.push(UsageIntervalRecord {
                project_id: 3,
                env: env.clone(),
                app_id: app_id.clone(),
                release_id: format!("rel-{}", j % 4),
                job_id: job_id.clone(),
                attempt: 1,
                start_unix_ms: start,
                end_unix_ms: start + 30_000,
                alloc_cpu_millis: 2_000,
                alloc_mem_mib: 2_048,
                obs_cpu_usec: 1_000_000,
                obs_mem_mib_sec: 30_720,
                tags: tags.clone(),
            });
        }
    }

    println!("\n[3] Usage Queries ({TOTAL_INTERVALS} intervals across {NUM_JOBS} jobs)");

    let store = MemoryStore::new();
    let opts = SegmentWriteOptions {
        row_group_rows: 2_000,
        int_encoding: IntEncoding::DeltaBinaryPacked,
        compression: CompressionCodec::Lz4Raw,
        ..SegmentWriteOptions::default()
    };
    let mut catalog = SegmentCatalog::with_options(DEFAULT_PARTITION_MS, opts).unwrap();

    let t_ing = Instant::now();
    let entries = catalog
        .append_usage_intervals(&store, &intervals, 1)
        .unwrap();
    let ing_ms = t_ing.elapsed().as_secs_f64() * 1_000.0;
    let total_bytes: u64 = entries.iter().map(|e| e.byte_len).sum();
    println!(
        "Ingested {TOTAL_INTERVALS} intervals into {} segment(s) ({total_bytes} bytes) in {ing_ms:.2} ms",
        entries.len()
    );

    let scope = QueryScope::project(3).with_allowed_envs(["prod"]);
    let t_q1 = Instant::now();
    let q1 = query_app_usage_hourly(
        &catalog,
        &store,
        &scope,
        "checkout",
        base_ts,
        base_ts + DEFAULT_PARTITION_MS,
        &BTreeMap::new(),
        Some("team"),
    )
    .unwrap();
    let q1_ms = t_q1.elapsed().as_secs_f64() * 1_000.0;
    println!(
        "Query 1 (hourly app=checkout, env=prod, group_by=team): {:.2} ms | intervals={} | buckets={} | pruned={}/{} RGs | bytes_read={}",
        q1_ms,
        q1.totals.interval_count,
        q1.buckets.len(),
        q1.stats.row_groups_pruned,
        q1.stats.row_groups_total,
        q1.stats.bytes_read
    );

    let mut run_filter = BTreeMap::new();
    run_filter.insert("run_id".to_owned(), "run-0251".to_owned());
    let t_q2 = Instant::now();
    let q2 = query_jobs_by_tags(
        &catalog,
        &store,
        &scope,
        base_ts,
        base_ts + DEFAULT_PARTITION_MS,
        &run_filter,
        None,
        50,
    )
    .unwrap();
    let q2_ms = t_q2.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(q2.jobs.len(), 1);
    println!(
        "Query 2 (high-card run_id=run-0251, env=prod):          {:.2} ms | matched={} | pruned={}/{} RGs | bytes_read={}",
        q2_ms,
        q2.jobs.len(),
        q2.stats.row_groups_pruned,
        q2.stats.row_groups_total,
        q2.stats.bytes_read
    );
}
