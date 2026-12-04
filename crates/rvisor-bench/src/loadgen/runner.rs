use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Barrier, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::http::{HttpClient, ParsedTarget, parse_job_id, parse_target};
use super::{LoadgenConfig, LoadgenReport, LoadgenTier};

/// Static hex digests matching `rvisor-infra-api` create payloads.
const DEFAULT_SPEC_DIGEST_HEX: &str =
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DEFAULT_IMAGE_DIGEST_HEX: &str =
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Monotonic salt counter so repeated runs in the same process never collide on `request_id`.
static RUN_SALT_COUNTER: AtomicU64 = AtomicU64::new(1);

pub(super) struct AttemptOutcome {
    pub(super) req_idx: usize,
    pub(super) is_retry: bool,
    pub(super) job_id: Option<String>,
}

pub(super) struct WorkerResult {
    pub(super) latencies_ns: Vec<u64>,
    pub(super) outcomes: Vec<AttemptOutcome>,
    pub(super) terminates_sent: u64,
    pub(super) terminates_ok: u64,
    pub(super) terminate_errors: u64,
}

/// Execute the loadgen workload and return the aggregated [`LoadgenReport`].
pub fn run_loadgen(config: &LoadgenConfig) -> Result<LoadgenReport, String> {
    if config.concurrency == 0 {
        return Err("--concurrency must be at least 1".to_owned());
    }
    if config.requests == 0 && config.retries > 0 {
        return Err("--retries cannot be > 0 when --requests is 0".to_owned());
    }

    let target = parse_target(&config.target)?;
    if config.requests == 0 {
        return Ok(LoadgenReport {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            target: config.target.clone(),
            tier: config.tier,
            requests: 0,
            concurrency: config.concurrency,
            retries_sent: 0,
            retries_matched: 0,
            terminates_sent: 0,
            terminates_ok: 0,
            terminate_errors: 0,
            elapsed_ms: 0.0,
            creates_per_sec: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            duplicates: 0,
            losses: 0,
        });
    }

    let n = config.requests;
    let r = config.retries;
    let total_tasks = n
        .checked_add(r)
        .ok_or_else(|| "requests + retries overflow".to_owned())?;
    let worker_count = config.concurrency.min(total_tasks).max(1);

    // Pre-build interleaved schedule only when retries > 0; otherwise workers pull
    // directly from an AtomicUsize range 0..n with zero allocation.
    let (schedule, attempts_per_req) = if r > 0 {
        let (sched, counts) = build_retry_schedule(n, r);
        (Some(sched), Some(counts))
    } else {
        (None, None)
    };

    // Coordinate exact-once terminate after all attempts for a req_idx complete
    // when both --terminate and --retries > 0 are enabled.
    let term_coord: Option<(Vec<AtomicU32>, Vec<OnceLock<String>>)> = if config.terminate && r > 0 {
        let counts = attempts_per_req.as_ref().unwrap();
        let remaining: Vec<AtomicU32> = counts.iter().map(|&c| AtomicU32::new(c)).collect();
        let mut sids = Vec::with_capacity(n);
        for _ in 0..n {
            sids.push(OnceLock::new());
        }
        Some((remaining, sids))
    } else {
        None
    };

    // Build reusable create request template once (every create request has identical
    // byte length; workers overwrite the 32-byte hex request_id in place).
    let (req_template, req_id_offset) = build_create_template(&target, config.tier);
    let run_salt = make_run_salt();
    let next_task = AtomicUsize::new(0);
    let start_barrier = Barrier::new(worker_count + 1);

    let (elapsed, worker_results) = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let target_ref = &target;
            let template_ref = &req_template;
            let schedule_ref = schedule.as_deref();
            let term_coord_ref = term_coord.as_ref();
            let next_task_ref = &next_task;
            let barrier_ref = &start_barrier;
            let per_worker_est = total_tasks / worker_count + 1;

            handles.push(scope.spawn(move || {
                let mut client = HttpClient::new(target_ref.addr, config.timeout);
                let mut req_buf = template_ref.clone();
                let mut term_buf = Vec::with_capacity(192);
                let mut latencies_ns = Vec::with_capacity(per_worker_est);
                let mut outcomes = Vec::with_capacity(per_worker_est);
                let mut terminates_sent = 0u64;
                let mut terminates_ok = 0u64;
                let mut terminate_errors = 0u64;

                barrier_ref.wait();

                loop {
                    let idx = next_task_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= total_tasks {
                        break;
                    }
                    let (req_idx, is_retry) = match schedule_ref {
                        Some(s) => s[idx],
                        None => (idx, false),
                    };

                    write_request_id_hex(
                        &mut req_buf[req_id_offset..req_id_offset + 32],
                        run_salt,
                        req_idx as u64 + 1,
                    );

                    let t0 = Instant::now();
                    let job_id = match client.send_request(&req_buf) {
                        Ok((status, body_bytes)) if (200..300).contains(&status) => {
                            let body = std::str::from_utf8(body_bytes).ok();
                            body.and_then(parse_job_id)
                        }
                        _ => None,
                    };
                    let dt_ns = t0.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                    latencies_ns.push(dt_ns);

                    if config.terminate {
                        if let Some((remaining, sids)) = term_coord_ref {
                            if let Some(ref sid) = job_id {
                                let _ = sids[req_idx].set(sid.clone());
                            }
                            if remaining[req_idx].fetch_sub(1, Ordering::AcqRel) == 1
                                && let Some(sid) = sids[req_idx].get()
                            {
                                terminates_sent += 1;
                                if send_terminate(&mut client, target_ref, sid, &mut term_buf) {
                                    terminates_ok += 1;
                                } else {
                                    terminate_errors += 1;
                                }
                            }
                        } else if let Some(ref sid) = job_id {
                            terminates_sent += 1;
                            if send_terminate(&mut client, target_ref, sid, &mut term_buf) {
                                terminates_ok += 1;
                            } else {
                                terminate_errors += 1;
                            }
                        }
                    }

                    outcomes.push(AttemptOutcome {
                        req_idx,
                        is_retry,
                        job_id,
                    });
                }

                WorkerResult {
                    latencies_ns,
                    outcomes,
                    terminates_sent,
                    terminates_ok,
                    terminate_errors,
                }
            }));
        }

        // Release all workers simultaneously and start monotonic timer.
        start_barrier.wait();
        let run_start = Instant::now();

        let mut results = Vec::with_capacity(worker_count);
        for h in handles {
            results.push(h.join().expect("loadgen worker thread panicked"));
        }
        (run_start.elapsed(), results)
    });

    Ok(aggregate_results(
        config,
        elapsed,
        worker_results,
        total_tasks,
    ))
}

fn build_retry_schedule(n: usize, r: usize) -> (Vec<(usize, bool)>, Vec<u32>) {
    let window = (n / 4).min(16);
    let mut emit_buckets: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut attempts_per_req = vec![1u32; n];

    for j in 0..r {
        let target = ((j as u128 * n as u128) / r as u128) as usize;
        let emit_after = (target + window).min(n - 1);
        emit_buckets[emit_after].push(target);
        attempts_per_req[target] = attempts_per_req[target].saturating_add(1);
    }

    let mut schedule = Vec::with_capacity(n + r);
    for (i, bucket) in emit_buckets.into_iter().enumerate() {
        schedule.push((i, false));
        for target in bucket {
            schedule.push((target, true));
        }
    }
    (schedule, attempts_per_req)
}

fn build_create_template(target: &ParsedTarget, tier: LoadgenTier) -> (Vec<u8>, usize) {
    let body_prefix = "request_id=";
    let body_suffix = format!(
        "\nspec_digest={DEFAULT_SPEC_DIGEST_HEX}\nimage_digest={DEFAULT_IMAGE_DIGEST_HEX}\ntier={}\n",
        tier.as_str()
    );
    let content_len = body_prefix.len() + 32 + body_suffix.len();
    let header = format!(
        "POST {}/v1/sandboxes HTTP/1.1\r\nHost: {}\r\nContent-Type: text/plain\r\nContent-Length: {content_len}\r\nConnection: keep-alive\r\n\r\n{body_prefix}",
        target.path_prefix, target.host_header
    );
    let req_id_offset = header.len();
    let mut buf = Vec::with_capacity(header.len() + 32 + body_suffix.len());
    buf.extend_from_slice(header.as_bytes());
    buf.extend_from_slice(&[b'0'; 32]);
    buf.extend_from_slice(body_suffix.as_bytes());
    (buf, req_id_offset)
}

fn send_terminate(
    client: &mut HttpClient,
    target: &ParsedTarget,
    job_id: &str,
    buf: &mut Vec<u8>,
) -> bool {
    buf.clear();
    let _ = write!(
        buf,
        "POST {}/v1/sandboxes/{job_id}/terminate HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
        target.path_prefix, target.host_header
    );
    matches!(client.send_request(buf), Ok((status, _)) if (200..300).contains(&status))
}

pub(super) fn aggregate_results(
    config: &LoadgenConfig,
    elapsed: Duration,
    worker_results: Vec<WorkerResult>,
    total_tasks: usize,
) -> LoadgenReport {
    let n = config.requests;
    let mut all_latencies = Vec::with_capacity(total_tasks);
    let mut orig_sids: Vec<Option<String>> = vec![None; n];
    let mut retries: Vec<(usize, Option<String>)> = Vec::with_capacity(config.retries);
    let mut terminates_sent = 0u64;
    let mut terminates_ok = 0u64;
    let mut terminate_errors = 0u64;

    for wr in worker_results {
        all_latencies.extend(wr.latencies_ns);
        terminates_sent += wr.terminates_sent;
        terminates_ok += wr.terminates_ok;
        terminate_errors += wr.terminate_errors;
        for outcome in wr.outcomes {
            if outcome.is_retry {
                retries.push((outcome.req_idx, outcome.job_id));
            } else {
                orig_sids[outcome.req_idx] = outcome.job_id;
            }
        }
    }

    let mut canonical_sids: Vec<Option<String>> = vec![None; n];
    let mut duplicates = 0u64;
    let mut seen_job_ids: HashMap<String, usize> = HashMap::with_capacity(n);

    // Pass 1: record original attempts and check cross-request job_id collisions.
    for (req_idx, sid_opt) in orig_sids.into_iter().enumerate() {
        if let Some(sid) = sid_opt {
            if let Some(&first_owner) = seen_job_ids.get(&sid) {
                if first_owner != req_idx {
                    duplicates += 1;
                }
            } else {
                seen_job_ids.insert(sid.clone(), req_idx);
            }
            canonical_sids[req_idx] = Some(sid);
        }
    }

    // Pass 2: fold deliberate retries against their request_id's canonical job_id.
    let mut retries_sent = 0u64;
    let mut retries_matched = 0u64;

    for (req_idx, retry_sid_opt) in retries {
        retries_sent += 1;
        let Some(retry_sid) = retry_sid_opt else {
            continue;
        };

        if let Some(canonical_sid) = &canonical_sids[req_idx] {
            if &retry_sid == canonical_sid {
                retries_matched += 1;
            } else {
                // Retry of the same request_id returned a DIFFERENT job_id!
                duplicates += 1;
                seen_job_ids.entry(retry_sid).or_insert(req_idx);
            }
        } else {
            if let Some(&first_owner) = seen_job_ids.get(&retry_sid) {
                if first_owner != req_idx {
                    duplicates += 1;
                }
            } else {
                seen_job_ids.insert(retry_sid.clone(), req_idx);
            }
            canonical_sids[req_idx] = Some(retry_sid);
        }
    }

    // Pass 3: compute losses AFTER folding all attempts per req_idx — a request
    // is lost iff no attempt returned a job_id.
    let losses = canonical_sids.iter().filter(|sid| sid.is_none()).count() as u64;

    all_latencies.sort_unstable();
    let p50_ms = percentile_ms(&all_latencies, 0.50);
    let p95_ms = percentile_ms(&all_latencies, 0.95);
    let p99_ms = percentile_ms(&all_latencies, 0.99);
    let max_ms = all_latencies
        .last()
        .map(|&ns| ns as f64 / 1_000_000.0)
        .unwrap_or(0.0);

    let elapsed_secs = elapsed.as_secs_f64();
    let succeeded_creates = n.saturating_sub(losses as usize);
    let creates_per_sec = if succeeded_creates > 0 {
        succeeded_creates as f64 / elapsed_secs.max(1e-9)
    } else {
        0.0
    };

    LoadgenReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        target: config.target.clone(),
        tier: config.tier,
        requests: n,
        concurrency: config.concurrency,
        retries_sent,
        retries_matched,
        terminates_sent,
        terminates_ok,
        terminate_errors,
        elapsed_ms: elapsed_secs * 1000.0,
        creates_per_sec,
        p50_ms,
        p95_ms,
        p99_ms,
        max_ms,
        duplicates,
        losses,
    }
}

fn percentile_ms(sorted_ns: &[u64], quantile: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_ns.len() as f64 * quantile).ceil() as usize)
        .saturating_sub(1)
        .min(sorted_ns.len() - 1);
    sorted_ns[idx] as f64 / 1_000_000.0
}

fn make_run_salt() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let seq = RUN_SALT_COUNTER.fetch_add(1, Ordering::Relaxed);
    nanos ^ pid.rotate_left(21) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn write_request_id_hex(dst: &mut [u8], hi: u64, lo: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&hi.to_be_bytes());
    bytes[8..16].copy_from_slice(&lo.to_be_bytes());
    for (i, &b) in bytes.iter().enumerate() {
        dst[i * 2] = HEX[(b >> 4) as usize];
        dst[i * 2 + 1] = HEX[(b & 0x0F) as usize];
    }
}
