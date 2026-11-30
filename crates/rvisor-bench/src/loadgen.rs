//! Concurrent control-plane HTTP/1.1 load generator (`rvisor-bench loadgen`, Package N5).
//!
//! Submits distinct sandbox create requests with unique 16-byte `request_id`s
//! across concurrent worker threads, optionally injects deliberate retries
//! reusing prior `request_id`s to verify exact-once idempotency, optionally
//! terminates each created sandbox, and reports throughput, latency percentiles,
//! duplicates, and losses in human-readable and `--json` formats.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Barrier, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum HTTP response header size accepted before failing the request.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Maximum HTTP response body size accepted before failing the request (16 MiB).
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Static hex digests matching `rvisor-infra-api` create payloads.
const DEFAULT_SPEC_DIGEST_HEX: &str =
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DEFAULT_IMAGE_DIGEST_HEX: &str =
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Monotonic salt counter so repeated runs in the same process never collide on `request_id`.
static RUN_SALT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Job tier sent in `POST /v1/sandboxes` payloads.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum LoadgenTier {
    #[default]
    OnDemand,
    Spot,
}

impl LoadgenTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnDemand => "on-demand",
            Self::Spot => "spot",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on-demand" => Ok(Self::OnDemand),
            "spot" => Ok(Self::Spot),
            _ => Err(format!(
                "invalid --tier `{s}`: expected `on-demand` or `spot`"
            )),
        }
    }
}

/// Configuration for [`run_loadgen`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadgenConfig {
    /// Target API endpoint URL (e.g. `http://127.0.0.1:8080`).
    pub target: String,
    /// Number of distinct sandbox create requests to issue.
    pub requests: usize,
    /// Number of concurrent HTTP worker threads.
    pub concurrency: usize,
    /// Number of deliberate duplicate retry requests reusing prior `request_id`s.
    pub retries: usize,
    /// Whether to also issue `POST /v1/sandboxes/<id>/terminate` for each created sandbox.
    pub terminate: bool,
    /// Job tier (`on-demand` or `spot`) included in create payloads.
    pub tier: LoadgenTier,
    /// Per-operation TCP read/write timeout.
    pub timeout: Duration,
}

impl Default for LoadgenConfig {
    fn default() -> Self {
        Self {
            target: String::new(),
            requests: 100,
            concurrency: 4,
            retries: 0,
            terminate: false,
            tier: LoadgenTier::OnDemand,
            timeout: Duration::from_secs(10),
        }
    }
}

/// Completed load generator report.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadgenReport {
    pub binary_version: String,
    pub target: String,
    pub tier: LoadgenTier,
    pub requests: usize,
    pub concurrency: usize,
    pub retries_sent: u64,
    pub retries_matched: u64,
    pub terminates_sent: u64,
    pub terminates_ok: u64,
    pub terminate_errors: u64,
    pub elapsed_ms: f64,
    pub creates_per_sec: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub duplicates: u64,
    pub losses: u64,
}

impl LoadgenReport {
    /// Format a concise human-readable summary.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor loadgen ===\n");
        out.push_str(&format!("binary_version   : {}\n", self.binary_version));
        out.push_str(&format!("target           : {}\n", self.target));
        out.push_str(&format!("tier             : {}\n", self.tier.as_str()));
        out.push_str(&format!(
            "requests         : {} (concurrency: {})\n",
            self.requests, self.concurrency
        ));
        out.push_str(&format!(
            "retries          : {} sent, {} matched\n",
            self.retries_sent, self.retries_matched
        ));
        if self.terminates_sent > 0 || self.terminate_errors > 0 {
            out.push_str(&format!(
                "terminates       : {} sent, {} ok, {} errors\n",
                self.terminates_sent, self.terminates_ok, self.terminate_errors
            ));
        }
        out.push_str(&format!("elapsed          : {:.2} ms\n", self.elapsed_ms));
        out.push_str(&format!("creates_per_sec  : {:.2}\n", self.creates_per_sec));
        out.push_str(&format!(
            "latency_ms       : p50={:.3}  p95={:.3}  p99={:.3}  max={:.3}\n",
            self.p50_ms, self.p95_ms, self.p99_ms, self.max_ms
        ));
        out.push_str(&format!("duplicates       : {}\n", self.duplicates));
        out.push_str(&format!("losses           : {}\n", self.losses));
        out
    }

    /// Format compact RFC 8259 JSON without external crates.
    pub fn format_json(&self) -> String {
        format!(
            "{{\"binary_version\":\"{}\",\"target\":\"{}\",\"tier\":\"{}\",\"requests\":{},\"concurrency\":{},\"retries_sent\":{},\"retries_matched\":{},\"terminates_sent\":{},\"terminates_ok\":{},\"terminate_errors\":{},\"elapsed_ms\":{:.3},\"creates_per_sec\":{:.3},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3},\"max_ms\":{:.3},\"duplicates\":{},\"losses\":{}}}",
            escape_json(&self.binary_version),
            escape_json(&self.target),
            self.tier.as_str(),
            self.requests,
            self.concurrency,
            self.retries_sent,
            self.retries_matched,
            self.terminates_sent,
            self.terminates_ok,
            self.terminate_errors,
            sanitize_f64(self.elapsed_ms),
            sanitize_f64(self.creates_per_sec),
            sanitize_f64(self.p50_ms),
            sanitize_f64(self.p95_ms),
            sanitize_f64(self.p99_ms),
            sanitize_f64(self.max_ms),
            self.duplicates,
            self.losses
        )
    }
}

#[derive(Clone, Debug)]
struct ParsedTarget {
    host_header: String,
    path_prefix: String,
    addr: SocketAddr,
}

fn parse_target(raw: &str) -> Result<ParsedTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target URL must not be empty".to_owned());
    }
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if trimmed.starts_with("https://") {
        return Err(format!(
            "unsupported https:// target `{trimmed}` (loadgen uses plain HTTP/1.1)"
        ));
    } else {
        trimmed
    };

    let (authority, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("missing host in target `{trimmed}`"));
    }

    let path_prefix = path_raw.trim_end_matches('/').to_owned();
    let connect_str = if has_explicit_port(authority) {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };

    let addr = connect_str
        .to_socket_addrs()
        .map_err(|e| format!("resolve target `{connect_str}`: {e}"))?
        .next()
        .ok_or_else(|| format!("target `{connect_str}` resolved to no socket addresses"))?;

    Ok(ParsedTarget {
        host_header: authority.to_owned(),
        path_prefix,
        addr,
    })
}

fn has_explicit_port(authority: &str) -> bool {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .split_once(']')
            .is_some_and(|(_, rest)| rest.starts_with(':'))
    } else {
        authority.contains(':')
    }
}

struct AttemptOutcome {
    req_idx: usize,
    is_retry: bool,
    sandbox_id: Option<String>,
}

struct WorkerResult {
    latencies_ns: Vec<u64>,
    outcomes: Vec<AttemptOutcome>,
    terminates_sent: u64,
    terminates_ok: u64,
    terminate_errors: u64,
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
                    let sandbox_id = match client.send_request(&req_buf) {
                        Ok((status, body_bytes)) if (200..300).contains(&status) => {
                            let body = std::str::from_utf8(body_bytes).ok();
                            body.and_then(parse_sandbox_id)
                        }
                        _ => None,
                    };
                    let dt_ns = t0.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                    latencies_ns.push(dt_ns);

                    if config.terminate {
                        if let Some((remaining, sids)) = term_coord_ref {
                            if let Some(ref sid) = sandbox_id {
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
                        } else if let Some(ref sid) = sandbox_id {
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
                        sandbox_id,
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
    sandbox_id: &str,
    buf: &mut Vec<u8>,
) -> bool {
    buf.clear();
    let _ = write!(
        buf,
        "POST {}/v1/sandboxes/{sandbox_id}/terminate HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
        target.path_prefix, target.host_header
    );
    matches!(client.send_request(buf), Ok((status, _)) if (200..300).contains(&status))
}

fn aggregate_results(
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
                retries.push((outcome.req_idx, outcome.sandbox_id));
            } else {
                orig_sids[outcome.req_idx] = outcome.sandbox_id;
            }
        }
    }

    let mut canonical_sids: Vec<Option<String>> = vec![None; n];
    let mut duplicates = 0u64;
    let mut seen_sandbox_ids: HashMap<String, usize> = HashMap::with_capacity(n);

    // Pass 1: record original attempts and check cross-request job_id collisions.
    for (req_idx, sid_opt) in orig_sids.into_iter().enumerate() {
        if let Some(sid) = sid_opt {
            if let Some(&first_owner) = seen_sandbox_ids.get(&sid) {
                if first_owner != req_idx {
                    duplicates += 1;
                }
            } else {
                seen_sandbox_ids.insert(sid.clone(), req_idx);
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
                seen_sandbox_ids.entry(retry_sid).or_insert(req_idx);
            }
        } else {
            if let Some(&first_owner) = seen_sandbox_ids.get(&retry_sid) {
                if first_owner != req_idx {
                    duplicates += 1;
                }
            } else {
                seen_sandbox_ids.insert(retry_sid.clone(), req_idx);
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

/// Extract `job_id` (or legacy `sandbox_id`) from a `key=value` or JSON HTTP response body.
pub fn parse_sandbox_id(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        for prefix in ["job_id=", "sandbox_id="] {
            if let Some(val) = trimmed.strip_prefix(prefix) {
                let val = val.trim();
                if !val.is_empty() {
                    return Some(val.to_owned());
                }
            }
        }
    }
    // Fallback for JSON responses like {"job_id":"0:1"} or {"sandbox_id":"0:1"}.
    for key in ["\"job_id\"", "\"sandbox_id\""] {
        if let Some(pos) = body.find(key) {
            let after_key = &body[pos + key.len()..];
            if let Some(after_colon) = after_key.trim_start().strip_prefix(':')
                && let Some(after_quote) = after_colon.trim_start().strip_prefix('"')
                && let Some(end_quote) = after_quote.find('"')
            {
                let val = after_quote[..end_quote].trim();
                if !val.is_empty() {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

/// Reusable single-thread HTTP/1.1 client supporting persistent keep-alive and
/// clean `Connection: close` responses with zero per-request buffer allocations.
struct HttpClient {
    addr: SocketAddr,
    timeout: Duration,
    stream: Option<TcpStream>,
    read_buf: Vec<u8>,
    chunked_buf: Vec<u8>,
    scratch: [u8; 4096],
}

enum BodySlice {
    ReadBuf(std::ops::Range<usize>),
    ChunkedBuf,
}

impl HttpClient {
    fn new(addr: SocketAddr, timeout: Duration) -> Self {
        Self {
            addr,
            timeout,
            stream: None,
            read_buf: Vec::with_capacity(4096),
            chunked_buf: Vec::new(),
            scratch: [0u8; 4096],
        }
    }

    fn connect(&mut self) -> io::Result<()> {
        let stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        self.stream = Some(stream);
        Ok(())
    }

    fn send_request(&mut self, req: &[u8]) -> io::Result<(u16, &[u8])> {
        // Attempt reuse of an existing keep-alive connection; if the server
        // closed it while idle (0 response bytes read), transparently reconnect once.
        let outcome = if self.stream.is_some() {
            match self.exchange_once(req) {
                Ok(ok) => Ok(ok),
                Err((e, true)) if is_idle_close(&e) => {
                    self.stream = None;
                    self.connect()?;
                    self.exchange_once(req).map_err(|(err, _)| {
                        self.stream = None;
                        err
                    })
                }
                Err((e, _)) => {
                    self.stream = None;
                    Err(e)
                }
            }
        } else {
            self.connect()?;
            self.exchange_once(req).map_err(|(err, _)| {
                self.stream = None;
                err
            })
        };

        outcome.map(|(status, slice)| {
            let bytes = match slice {
                BodySlice::ReadBuf(range) => &self.read_buf[range],
                BodySlice::ChunkedBuf => &self.chunked_buf[..],
            };
            (status, bytes)
        })
    }

    /// Returns `Err((io_err, before_any_response_bytes))`.
    fn exchange_once(&mut self, req: &[u8]) -> Result<(u16, BodySlice), (io::Error, bool)> {
        let stream = self.stream.as_mut().unwrap();
        if let Err(e) = stream.write_all(req) {
            return Err((e, true));
        }

        self.read_buf.clear();

        // 1. Read until `\r\n\r\n` header terminator.
        let header_end = loop {
            if let Some(pos) = find_header_end(&self.read_buf) {
                break pos;
            }
            if self.read_buf.len() >= MAX_HEADER_BYTES {
                return Err((
                    io::Error::new(ErrorKind::InvalidData, "HTTP response headers too large"),
                    false,
                ));
            }
            match stream.read(&mut self.scratch) {
                Ok(0) => {
                    return Err((
                        io::Error::new(ErrorKind::UnexpectedEof, "EOF reading HTTP headers"),
                        self.read_buf.is_empty(),
                    ));
                }
                Ok(n) => self.read_buf.extend_from_slice(&self.scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err((e, self.read_buf.is_empty())),
            }
        };

        let header_str = std::str::from_utf8(&self.read_buf[..header_end - 4]).map_err(|_| {
            (
                io::Error::new(ErrorKind::InvalidData, "non-UTF8 HTTP response headers"),
                false,
            )
        })?;

        let mut lines = header_str.split("\r\n");
        let status_line = lines.next().ok_or_else(|| {
            (
                io::Error::new(ErrorKind::InvalidData, "empty HTTP status line"),
                false,
            )
        })?;
        let mut status_parts = status_line.split_whitespace();
        let version = status_parts.next().unwrap_or("");
        let status: u16 = status_parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| {
                (
                    io::Error::new(ErrorKind::InvalidData, "invalid HTTP status code"),
                    false,
                )
            })?;

        let mut content_length: Option<usize> = None;
        let mut invalid_content_length = false;
        let mut chunked = false;
        let mut keep_alive = !version.eq_ignore_ascii_case("HTTP/1.0");

        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let name = name.trim();
                let val = val.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    match val.parse::<usize>() {
                        Ok(len) => content_length = Some(len),
                        Err(_) => invalid_content_length = true,
                    }
                } else if name.eq_ignore_ascii_case("transfer-encoding") {
                    if contains_ascii_ignore_case(val, "chunked") {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("connection") {
                    if contains_ascii_ignore_case(val, "close") {
                        keep_alive = false;
                    } else if contains_ascii_ignore_case(val, "keep-alive") {
                        keep_alive = true;
                    }
                }
            }
        }

        // 2. Read body per RFC 9112 §6.3 precedence:
        //    bodyless (1xx/204/304) > Transfer-Encoding: chunked > Content-Length > EOF.
        let is_bodyless = (100..200).contains(&status) || status == 204 || status == 304;
        let body_slice = if is_bodyless {
            if self.read_buf.len() > header_end {
                keep_alive = false;
            }
            BodySlice::ReadBuf(header_end..header_end)
        } else if chunked {
            self.chunked_buf.clear();
            let end_cursor = read_chunked_body(
                stream,
                &mut self.read_buf,
                &mut self.scratch,
                &mut self.chunked_buf,
                header_end,
            )
            .map_err(|e| (e, false))?;
            if self.read_buf.len() > end_cursor {
                keep_alive = false;
            }
            BodySlice::ChunkedBuf
        } else if invalid_content_length {
            return Err((
                io::Error::new(ErrorKind::InvalidData, "invalid Content-Length header"),
                false,
            ));
        } else if let Some(cl) = content_length {
            if cl > MAX_BODY_BYTES {
                return Err((
                    io::Error::new(
                        ErrorKind::InvalidData,
                        format!("HTTP response body {cl} exceeds max {MAX_BODY_BYTES}"),
                    ),
                    false,
                ));
            }
            let total_needed = header_end.checked_add(cl).ok_or_else(|| {
                (
                    io::Error::new(ErrorKind::InvalidData, "HTTP Content-Length overflow"),
                    false,
                )
            })?;
            while self.read_buf.len() < total_needed {
                match stream.read(&mut self.scratch) {
                    Ok(0) => {
                        return Err((
                            io::Error::new(ErrorKind::UnexpectedEof, "truncated HTTP body"),
                            false,
                        ));
                    }
                    Ok(n) => self.read_buf.extend_from_slice(&self.scratch[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err((e, false)),
                }
            }
            if self.read_buf.len() > total_needed {
                // Unexpected trailing bytes; close connection so framing stays clean.
                keep_alive = false;
            }
            BodySlice::ReadBuf(header_end..total_needed)
        } else {
            keep_alive = false;
            loop {
                if self.read_buf.len().saturating_sub(header_end) > MAX_BODY_BYTES {
                    return Err((
                        io::Error::new(
                            ErrorKind::InvalidData,
                            format!("HTTP response body exceeds max {MAX_BODY_BYTES}"),
                        ),
                        false,
                    ));
                }
                match stream.read(&mut self.scratch) {
                    Ok(0) => break,
                    Ok(n) => self.read_buf.extend_from_slice(&self.scratch[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err((e, false)),
                }
            }
            BodySlice::ReadBuf(header_end..self.read_buf.len())
        };

        if !keep_alive {
            self.stream = None;
        }

        Ok((status, body_slice))
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn read_chunked_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    scratch: &mut [u8; 4096],
    out: &mut Vec<u8>,
    mut cursor: usize,
) -> io::Result<usize> {
    loop {
        // Compact consumed prefix on large chunked streams so read_buf stays bounded.
        if cursor >= 64 * 1024 {
            buf.drain(..cursor);
            cursor = 0;
        }

        // Ensure we have the chunk-size line ending in `\r\n`.
        let line_end = loop {
            if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            if buf.len().saturating_sub(cursor) >= MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "chunked size line too large",
                ));
            }
            match stream.read(scratch) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF in chunked header",
                    ));
                }
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };

        let size_line = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid chunk size UTF-8"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid chunk size hex",
            ));
        }
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid chunk size hex"))?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Read optional trailer lines until the empty `\r\n` terminator.
            let trailer_start = cursor;
            loop {
                let trailer_line_end = loop {
                    if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                        break cursor + rel;
                    }
                    if buf.len().saturating_sub(trailer_start) >= MAX_HEADER_BYTES {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "chunked trailers too large",
                        ));
                    }
                    match stream.read(scratch) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "EOF in chunked trailers",
                            ));
                        }
                        Ok(n) => buf.extend_from_slice(&scratch[..n]),
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                };
                if trailer_line_end == cursor {
                    return Ok(cursor + 2);
                }
                cursor = trailer_line_end + 2;
            }
        }

        let next_out_len = out
            .len()
            .checked_add(chunk_len)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunked body size overflow"))?;
        if next_out_len > MAX_BODY_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("chunked HTTP response body exceeds max {MAX_BODY_BYTES}"),
            ));
        }

        let data_end = cursor
            .checked_add(chunk_len)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunked cursor overflow"))?;
        let needed = data_end
            .checked_add(2)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunked cursor overflow"))?;
        while buf.len() < needed {
            match stream.read(scratch) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF in chunked data",
                    ));
                }
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if &buf[data_end..needed] != b"\r\n" {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid chunk terminator (expected CRLF)",
            ));
        }
        out.extend_from_slice(&buf[cursor..data_end]);
        cursor = needed;
    }
}

fn is_idle_close(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
    )
}

fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

fn escape_json(s: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) <= 0x1F => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn parse_sandbox_id_handles_kv_and_json() {
        assert_eq!(
            parse_sandbox_id("sandbox_id=0:42\n"),
            Some("0:42".to_owned())
        );
        assert_eq!(
            parse_sandbox_id("status=ready\nsandbox_id=3:99\n"),
            Some("3:99".to_owned())
        );
        assert_eq!(
            parse_sandbox_id("{\"sandbox_id\": \"1:7\"}"),
            Some("1:7".to_owned())
        );
        assert_eq!(parse_sandbox_id("status=ok\n"), None);
    }

    #[test]
    fn loadgen_detects_duplicates_and_verifies_idempotency() {
        // 1. Broken server: assigns a brand-new sandbox_id on every request, ignoring request_id.
        let broken_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let broken_addr = broken_listener.local_addr().unwrap();
        let broken_srv = thread::spawn(move || {
            let mut seq = 0u64;
            for stream in broken_listener.incoming().take(24) {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                seq += 1;
                let body = format!("sandbox_id=0:{seq}\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let broken_report = run_loadgen(&LoadgenConfig {
            target: format!("http://{broken_addr}"),
            requests: 12,
            concurrency: 4,
            retries: 12,
            terminate: false,
            tier: LoadgenTier::OnDemand,
            timeout: Duration::from_secs(5),
        })
        .expect("run loadgen against broken server");
        let _ = broken_srv.join();

        assert_eq!(broken_report.requests, 12);
        assert_eq!(broken_report.retries_sent, 12);
        assert_eq!(broken_report.retries_matched, 0);
        assert_eq!(broken_report.duplicates, 12);
        assert_eq!(broken_report.losses, 0);

        // 2. Proper idempotent server: deduplicates by request_id and supports keep-alive.
        let ok_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok_addr = ok_listener.local_addr().unwrap();
        ok_listener.set_nonblocking(true).unwrap();
        let table: Arc<Mutex<(u64, HashMap<String, String>)>> =
            Arc::new(Mutex::new((0, HashMap::new())));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ok_srv = {
            let table = Arc::clone(&table);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut conns = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match ok_listener.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_nodelay(true);
                            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                            let table = Arc::clone(&table);
                            conns.push(thread::spawn(move || {
                                let mut buf = [0u8; 4096];
                                while let Ok(n) = s.read(&mut buf) {
                                    if n == 0 {
                                        break;
                                    }
                                    let text = String::from_utf8_lossy(&buf[..n]);
                                    let req_id = text
                                        .lines()
                                        .find_map(|l| l.strip_prefix("request_id="))
                                        .unwrap_or("")
                                        .trim()
                                        .to_owned();
                                    let sid = {
                                        let mut guard = table.lock().unwrap();
                                        if let Some(existing) = guard.1.get(&req_id) {
                                            existing.clone()
                                        } else {
                                            guard.0 += 1;
                                            let sid = format!("0:{}", guard.0);
                                            guard.1.insert(req_id, sid.clone());
                                            sid
                                        }
                                    };
                                    let body = format!("sandbox_id={sid}\n");
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                                        body.len()
                                    );
                                    if s.write_all(resp.as_bytes()).is_err() {
                                        break;
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
                for h in conns {
                    let _ = h.join();
                }
            })
        };

        let ok_report = run_loadgen(&LoadgenConfig {
            target: format!("http://{ok_addr}"),
            requests: 16,
            concurrency: 4,
            retries: 16,
            terminate: false,
            tier: LoadgenTier::Spot,
            timeout: Duration::from_secs(5),
        })
        .expect("run loadgen against idempotent server");
        stop.store(true, Ordering::Release);
        let _ = ok_srv.join();

        assert_eq!(ok_report.requests, 16);
        assert_eq!(ok_report.retries_sent, 16);
        assert_eq!(ok_report.retries_matched, 16);
        assert_eq!(ok_report.duplicates, 0);
        assert_eq!(ok_report.losses, 0);
        assert!(ok_report.p50_ms <= ok_report.p95_ms);
        assert!(ok_report.p95_ms <= ok_report.p99_ms);
        assert!(ok_report.p99_ms <= ok_report.max_ms);
        let json = ok_report.format_json();
        assert!(json.contains("\"duplicates\":0"));
        assert!(json.contains("\"losses\":0"));
        assert!(json.contains("\"retries_matched\":16"));
    }

    #[test]
    fn fail_then_retry_succeeds_counts_zero_losses_and_zero_duplicates() {
        // 1. Direct aggregate_results check: original attempt fails (None), retry succeeds.
        let cfg = LoadgenConfig {
            target: "http://127.0.0.1:1".to_owned(),
            requests: 3,
            concurrency: 1,
            retries: 4,
            terminate: false,
            tier: LoadgenTier::OnDemand,
            timeout: Duration::from_secs(1),
        };
        let worker = WorkerResult {
            latencies_ns: vec![1_000; 7],
            outcomes: vec![
                // req 0: original fails, retry succeeds -> NOT lost.
                AttemptOutcome {
                    req_idx: 0,
                    is_retry: false,
                    sandbox_id: None,
                },
                AttemptOutcome {
                    req_idx: 0,
                    is_retry: true,
                    sandbox_id: Some("0:10".to_owned()),
                },
                // req 1: original fails, retry 1 succeeds, retry 2 matches -> NOT lost, 1 matched.
                AttemptOutcome {
                    req_idx: 1,
                    is_retry: false,
                    sandbox_id: None,
                },
                AttemptOutcome {
                    req_idx: 1,
                    is_retry: true,
                    sandbox_id: Some("0:11".to_owned()),
                },
                AttemptOutcome {
                    req_idx: 1,
                    is_retry: true,
                    sandbox_id: Some("0:11".to_owned()),
                },
                // req 2: original succeeds, retry fails -> still NOT lost.
                AttemptOutcome {
                    req_idx: 2,
                    is_retry: false,
                    sandbox_id: Some("0:12".to_owned()),
                },
                AttemptOutcome {
                    req_idx: 2,
                    is_retry: true,
                    sandbox_id: None,
                },
            ],
            terminates_sent: 0,
            terminates_ok: 0,
            terminate_errors: 0,
        };
        let report = aggregate_results(&cfg, Duration::from_millis(10), vec![worker], 7);
        assert_eq!(report.losses, 0);
        assert_eq!(report.duplicates, 0);
        assert_eq!(report.retries_sent, 4);
        assert_eq!(report.retries_matched, 1);

        // 2. Truly lost request (neither original nor retry returns a job_id) IS counted.
        let lost_cfg = LoadgenConfig {
            requests: 2,
            retries: 2,
            ..cfg
        };
        let lost_worker = WorkerResult {
            latencies_ns: vec![1_000; 4],
            outcomes: vec![
                AttemptOutcome {
                    req_idx: 0,
                    is_retry: false,
                    sandbox_id: None,
                },
                AttemptOutcome {
                    req_idx: 0,
                    is_retry: true,
                    sandbox_id: Some("0:20".to_owned()),
                },
                AttemptOutcome {
                    req_idx: 1,
                    is_retry: false,
                    sandbox_id: None,
                },
                AttemptOutcome {
                    req_idx: 1,
                    is_retry: true,
                    sandbox_id: None,
                },
            ],
            terminates_sent: 0,
            terminates_ok: 0,
            terminate_errors: 0,
        };
        let lost_report =
            aggregate_results(&lost_cfg, Duration::from_millis(10), vec![lost_worker], 4);
        assert_eq!(lost_report.losses, 1);
        assert_eq!(lost_report.duplicates, 0);

        // 3. End-to-end run_loadgen against a server that returns 500 on the first attempt
        //    of every request_id and 200 with a unique job_id on the retry.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let mut seen_once: HashMap<String, Option<String>> = HashMap::new();
            let mut seq = 0u64;
            for stream in listener.incoming().take(16) {
                let Ok(mut s) = stream else { break };
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let Some(text) = read_test_http_request(&mut s) else {
                    continue;
                };
                let req_id = text
                    .lines()
                    .find_map(|l| l.strip_prefix("request_id="))
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let resp = match seen_once.get(&req_id) {
                    None => {
                        seen_once.insert(req_id, None);
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_owned()
                    }
                    Some(None) => {
                        seq += 1;
                        let sid = format!("0:{seq}");
                        seen_once.insert(req_id, Some(sid.clone()));
                        let body = format!("job_id={sid}\n");
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    Some(Some(sid)) => {
                        let body = format!("job_id={sid}\n");
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let e2e_report = run_loadgen(&LoadgenConfig {
            target: format!("http://{addr}"),
            requests: 8,
            concurrency: 1,
            retries: 8,
            terminate: false,
            tier: LoadgenTier::OnDemand,
            timeout: Duration::from_secs(5),
        })
        .expect("run loadgen against fail-then-succeed server");
        srv.join().unwrap();

        assert_eq!(e2e_report.requests, 8);
        assert_eq!(e2e_report.retries_sent, 8);
        assert_eq!(e2e_report.losses, 0);
        assert_eq!(e2e_report.duplicates, 0);
    }

    fn read_test_http_request(stream: &mut TcpStream) -> Option<String> {
        let mut buf = Vec::with_capacity(1024);
        let mut scratch = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = find_header_end(&buf) {
                break pos;
            }
            match stream.read(&mut scratch) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        };
        let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
        let content_len: usize = header_str
            .split("\r\n")
            .filter_map(|line| line.split_once(':'))
            .find_map(|(k, v)| {
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let total = header_end + content_len;
        while buf.len() < total {
            match stream.read(&mut scratch) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        Some(String::from_utf8_lossy(&buf[..buf.len().min(total)]).into_owned())
    }

    fn send_single_raw_response(
        raw_resp: &'static [u8],
        keep_open: bool,
    ) -> (io::Result<(u16, Vec<u8>)>, bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = [0u8; 1024];
            let _ = s.read(&mut req_buf);
            let _ = s.write_all(raw_resp);
            let _ = s.flush();
            if keep_open {
                let _ = done_rx.recv_timeout(Duration::from_secs(3));
            }
        });

        let mut client = HttpClient::new(addr, Duration::from_secs(2));
        let req = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let res = client
            .send_request(req)
            .map(|(status, body)| (status, body.to_vec()));
        let stream_kept = client.stream.is_some();
        let _ = done_tx.send(());
        srv.join().unwrap();
        (res, stream_kept)
    }

    #[test]
    fn http_framing_chunked_takes_precedence_over_content_length() {
        // RFC 9112 §6.3: Transfer-Encoding: chunked overrides Content-Length.
        // Keep socket open to prove the client does NOT wait for 99999 bytes.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 99999\r\nTransfer-Encoding: chunked\r\n\r\n10\r\njob_id=0:777777\n\r\n0\r\nX-Trailer: ok\r\n\r\n";
        let t0 = Instant::now();
        let (res, stream_kept) = send_single_raw_response(raw, true);
        let (status, body) =
            res.expect("chunked response must succeed despite huge Content-Length");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "client stalled waiting for Content-Length"
        );
        assert_eq!(status, 200);
        assert_eq!(body, b"job_id=0:777777\n");
        assert!(stream_kept);
    }

    #[test]
    fn http_framing_rejects_premature_eof_in_chunked_trailers() {
        // Case 1: EOF immediately after `0\r\n` without terminating empty `\r\n`.
        let raw1 = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n";
        let (res1, stream_kept1) = send_single_raw_response(raw1, false);
        let err1 = res1.expect_err("premature EOF after 0-chunk must fail");
        assert_eq!(err1.kind(), ErrorKind::UnexpectedEof);
        assert!(
            !stream_kept1,
            "connection must not stay keep-alive after premature trailer EOF"
        );

        // Case 2: EOF after a trailer header line without final empty `\r\n`.
        let raw2 =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-Checksum: 123\r\n";
        let (res2, stream_kept2) = send_single_raw_response(raw2, false);
        let err2 = res2.expect_err("premature EOF in chunked trailers must fail");
        assert_eq!(err2.kind(), ErrorKind::UnexpectedEof);
        assert!(!stream_kept2);
    }

    #[test]
    fn http_framing_rejects_bad_chunk_terminator() {
        // Chunk payload must be followed by `\r\n`, not arbitrary bytes (`XX`).
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n";
        let (res, stream_kept) = send_single_raw_response(raw, false);
        let err = res.expect_err("invalid chunk terminator must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!stream_kept);
    }

    #[test]
    fn http_framing_handles_bodyless_204_and_304_without_stalling() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
            let mut req_buf = [0u8; 1024];

            // Request 1 -> 204 No Content (no Content-Length, keep-alive stays open).
            let _ = s.read(&mut req_buf).unwrap();
            s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();

            // Request 2 -> 304 Not Modified (with Content-Length metadata header, 0 body bytes).
            let _ = s.read(&mut req_buf).unwrap();
            s.write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 4096\r\n\r\n")
                .unwrap();

            // Request 3 -> 200 OK over the same persistent connection.
            let _ = s.read(&mut req_buf).unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
        });

        // Use a 5s timeout so stalling on 204/304 would be immediately caught.
        let mut client = HttpClient::new(addr, Duration::from_secs(5));
        let req = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";

        let t0 = Instant::now();
        let (s1, b1) = client.send_request(req).expect("204 should succeed");
        assert_eq!((s1, b1), (204, &b""[..]));
        assert!(client.stream.is_some());

        let (s2, b2) = client.send_request(req).expect("304 should succeed");
        assert_eq!((s2, b2), (304, &b""[..]));
        assert!(client.stream.is_some());

        let (s3, b3) = client
            .send_request(req)
            .expect("200 on reused conn should succeed");
        assert_eq!((s3, b3), (200, &b"ok"[..]));

        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "bodyless 204/304 stalled unexpectedly: {:?}",
            t0.elapsed()
        );
        drop(client);
        srv.join().unwrap();
    }

    #[test]
    fn http_framing_rejects_oversized_and_overflowing_lengths() {
        // Overflowing Content-Length (usize::MAX) and oversized Content-Length (> 16 MiB).
        let raw_cl_overflow = b"HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n";
        let (res1, _) = send_single_raw_response(raw_cl_overflow, false);
        assert_eq!(res1.unwrap_err().kind(), ErrorKind::InvalidData);

        let raw_cl_too_big = b"HTTP/1.1 200 OK\r\nContent-Length: 33554432\r\n\r\n";
        let (res2, _) = send_single_raw_response(raw_cl_too_big, false);
        assert_eq!(res2.unwrap_err().kind(), ErrorKind::InvalidData);

        // Overflowing and oversized chunk sizes.
        let raw_chunk_overflow =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n";
        let (res3, _) = send_single_raw_response(raw_chunk_overflow, false);
        assert_eq!(res3.unwrap_err().kind(), ErrorKind::InvalidData);

        let raw_chunk_too_big = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2000000\r\n";
        let (res4, _) = send_single_raw_response(raw_chunk_too_big, false);
        assert_eq!(res4.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn escape_json_escapes_control_characters() {
        let raw = "a\"b\\c\nd\re\tf\x00g\x07h\x08i\x0cj\x1fk";
        assert_eq!(
            escape_json(raw),
            r#"a\"b\\c\nd\re\tf\u0000g\u0007h\u0008i\u000cj\u001fk"#
        );
    }
}
