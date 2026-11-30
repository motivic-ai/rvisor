//! Hermetic live-worker upgrade cutover benchmark (`SCM_RIGHTS` side-by-side vs `execve`+`memfd`).
//!
//! Compares two live-worker binary-cutover mechanisms in the same run on the same machine, using
//! 100% safe Rust (`#![forbid(unsafe_code)]`) and zero external binaries (the `rvisor-bench` binary
//! spawns itself in internal helper modes):
//!
//! 1. **Side-by-side spawn + `AF_UNIX` `SCM_RIGHTS` handover:** Blue spawns a fresh Green child,
//!    waits for Green `READY` (while Blue remains live!), then freezes writes on `N` active sandbox
//!    control sockets, transfers all `N` FDs in safe `SCM_RIGHTS` batches (`rvisor_ring::send_all_fds`,
//!    respecting Linux `SCM_MAX_FD = 253` via `MAX_FDS_PER_MSG = 128`) plus the serialized worker
//!    state envelope over a Unix domain socket, verifies Green immediately exchanges a live
//!    ping-pong byte on all `N` transferred FDs, and waits for Green's `ACK`. Blue stays alive
//!    until `ACK`, so rollback on Green crash is instant and lossless.
//!
//! 2. **In-place `execve` + inherited FDs + `memfd` state envelope:** A Blue worker helper holding
//!    `N` active sandbox control sockets freezes writes, serializes the identical worker state
//!    envelope into a `memfd` (`rvisor_ring::MemfdRegion`), clears `FD_CLOEXEC` on the `memfd`,
//!    sync socket, and all `N` control sockets (`rustix::io::fcntl_setfd`), and replaces itself
//!    in-place via `std::os::unix::process::CommandExt::exec`. Green wakes up, adopts the inherited
//!    FDs safely on Linux via `pidfd_open(self) + pidfd_getfd`, reads and verifies the state
//!    envelope from `memfd`, and immediately exchanges a live ping-pong byte on all `N` sockets.
//!    Because Blue is replaced before Green starts, the entire `execve` + ELF load + state parse +
//!    FD adoption time is part of the blackout pause, and rollback is not available after `execve`.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::{FdFlags, fcntl_setfd};
use rvisor_ring::{MAX_FDS_PER_MSG, MemfdRegion, recv_all_fds, send_all_fds};

/// Default FD counts measured by `rvisor-bench cutover`.
pub const DEFAULT_FD_COUNTS: &[usize] = &[1, 16, 64, 256];

/// Default measured iterations per FD count.
pub const DEFAULT_ITERS: usize = 10;

/// Default unmeasured warm-up iterations per FD count.
pub const DEFAULT_WARMUP: usize = 1;

const STATE_MAGIC: [u8; 4] = *b"RVCU";
const STATE_VERSION: u16 = 1;
const STATE_HEADER_LEN: usize = 26;
const STATE_ENTRY_LEN: usize = 64;

const CTRL_READY: u8 = b'R';
const CTRL_PREPARED: u8 = b'P';
const CTRL_GO: u8 = b'G';
const CTRL_ACK: u8 = b'K';

const IO_TIMEOUT: Duration = Duration::from_secs(15);

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration for [`run_cutover_benchmark`].
#[derive(Clone, Debug)]
pub struct CutoverBenchConfig {
    /// Active sandbox control-socket FD counts to benchmark.
    pub fd_counts: Vec<usize>,
    /// Measured iterations per FD count and mechanism.
    pub iters: usize,
    /// Unmeasured warm-up iterations per FD count and mechanism.
    pub warmup: usize,
    /// Path to the `rvisor-bench` binary for spawning internal helper modes.
    /// Defaults to [`std::env::current_exe()`].
    pub helper_bin: Option<PathBuf>,
}

impl Default for CutoverBenchConfig {
    fn default() -> Self {
        Self {
            fd_counts: DEFAULT_FD_COUNTS.to_vec(),
            iters: DEFAULT_ITERS,
            warmup: DEFAULT_WARMUP,
            helper_bin: None,
        }
    }
}

/// Summary statistics over a set of latency samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatencyStats {
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

impl LatencyStats {
    /// Computes min / p50 / p95 / max from a non-empty slice of samples.
    pub fn from_samples(samples: &[f64]) -> Result<Self, String> {
        if samples.is_empty() {
            return Err("cannot compute latency stats from empty sample set".into());
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let min = sorted[0];
        let max = sorted[n - 1];
        let p50 = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        };
        let p95_idx = ((n as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        let p95 = sorted[p95_idx];
        Ok(Self { min, p50, p95, max })
    }
}

/// Single-iteration measurement returned by [`run_single_scm_cutover`] or [`run_single_exec_cutover`].
#[derive(Clone, Copy, Debug)]
pub struct SingleCutoverSample {
    /// End-to-end cutover wall time in milliseconds.
    pub total_cutover_ms: f64,
    /// Exact blackout pause (Blue freeze -> Green first live ping received on all `N` FDs) in microseconds.
    pub quiesce_pause_us: f64,
    /// Serialized worker state envelope size in bytes.
    pub state_bytes: usize,
    /// Number of `SCM_RIGHTS` batches required (for SCM_RIGHTS path; 0 for execve).
    pub scm_batches: usize,
    /// Whether Blue stays alive until Green ACKs (enabling instant lossless rollback).
    pub rollback_ready: bool,
}

/// Aggregated comparison row for one FD count `N`.
#[derive(Clone, Debug)]
pub struct CutoverRow {
    pub fds: usize,
    pub scm_batches: usize,
    pub state_bytes: usize,
    pub scm_total_ms: LatencyStats,
    pub scm_quiesce_us: LatencyStats,
    pub scm_rollback_ready: bool,
    pub exec_total_ms: LatencyStats,
    pub exec_quiesce_us: LatencyStats,
    pub exec_rollback_ready: bool,
}

/// Full benchmark report for `rvisor-bench cutover`.
#[derive(Clone, Debug)]
pub struct CutoverReport {
    pub binary_version: String,
    pub host: String,
    pub iters: usize,
    pub warmup: usize,
    pub max_fds_per_scm_msg: usize,
    pub rows: Vec<CutoverRow>,
}

impl CutoverReport {
    /// Formats a clean Markdown comparison table.
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== rvisor live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd) ==="
        );
        let _ = writeln!(
            out,
            "host: {} | binary_version: {} | iters={} warmup={} | SCM_RIGHTS batch_limit={} (Linux SCM_MAX_FD=253)",
            self.host, self.binary_version, self.iters, self.warmup, self.max_fds_per_scm_msg
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| FDs | SCM batches | State | Mechanism | total_cutover_ms (min / p50 / p95 / max) | quiesce_pause_us (min / p50 / p95 / max) | Rollback |"
        );
        let _ = writeln!(out, "|---:|---:|---:|---|---:|---:|---|");
        for row in &self.rows {
            let _ = writeln!(
                out,
                "| {} | {} | {} B | SCM_RIGHTS (side-by-side) | {:.2} / {:.2} / {:.2} / {:.2} | {:.1} / {:.1} / {:.1} / {:.1} | {} |",
                row.fds,
                row.scm_batches,
                row.state_bytes,
                row.scm_total_ms.min,
                row.scm_total_ms.p50,
                row.scm_total_ms.p95,
                row.scm_total_ms.max,
                row.scm_quiesce_us.min,
                row.scm_quiesce_us.p50,
                row.scm_quiesce_us.p95,
                row.scm_quiesce_us.max,
                if row.scm_rollback_ready {
                    "instant (Blue alive until ACK)"
                } else {
                    "none"
                }
            );
            let _ = writeln!(
                out,
                "| {} | n/a | {} B | execve + memfd (in-place) | {:.2} / {:.2} / {:.2} / {:.2} | {:.1} / {:.1} / {:.1} / {:.1} | {} |",
                row.fds,
                row.state_bytes,
                row.exec_total_ms.min,
                row.exec_total_ms.p50,
                row.exec_total_ms.p95,
                row.exec_total_ms.max,
                row.exec_quiesce_us.min,
                row.exec_quiesce_us.p50,
                row.exec_quiesce_us.p95,
                row.exec_quiesce_us.max,
                if row.exec_rollback_ready {
                    "instant"
                } else {
                    "none (Blue replaced before Green starts)"
                }
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "Quiesce blackout ratio (execve p50 / SCM_RIGHTS p50):");
        for row in &self.rows {
            let ratio = if row.scm_quiesce_us.p50 > 0.0 {
                row.exec_quiesce_us.p50 / row.scm_quiesce_us.p50
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "  fds={:<4} scm_quiesce_p50={:>7.1} us | execve_quiesce_p50={:>7.1} us | ratio={:.2}x",
                row.fds, row.scm_quiesce_us.p50, row.exec_quiesce_us.p50, ratio
            );
        }
        out
    }

    /// Formats a compact JSON report with min/p50/p95/max for every FD count and mechanism.
    pub fn format_json(&self) -> String {
        let mut out = String::new();
        let _ = write!(
            out,
            "{{\"benchmark\":\"cutover\",\"binary_version\":\"{}\",\"host\":\"{}\",\"iters\":{},\"warmup\":{},\"max_fds_per_scm_msg\":{},\"rows\":[",
            json_escape(&self.binary_version),
            json_escape(&self.host),
            self.iters,
            self.warmup,
            self.max_fds_per_scm_msg
        );
        for (idx, row) in self.rows.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"fds\":{},\"scm_batches\":{},\"state_bytes\":{},\
                 \"scm_rights\":{{\"total_cutover_ms\":{},\"quiesce_pause_us\":{},\"rollback_ready\":{}}},\
                 \"execve_memfd\":{{\"total_cutover_ms\":{},\"quiesce_pause_us\":{},\"rollback_ready\":{}}}}}",
                row.fds,
                row.scm_batches,
                row.state_bytes,
                format_stats_json(row.scm_total_ms),
                format_stats_json(row.scm_quiesce_us),
                row.scm_rollback_ready,
                format_stats_json(row.exec_total_ms),
                format_stats_json(row.exec_quiesce_us),
                row.exec_rollback_ready,
            );
        }
        out.push_str("]}");
        out
    }
}

fn format_stats_json(s: LatencyStats) -> String {
    format!(
        "{{\"min\":{:.3},\"p50\":{:.3},\"p95\":{:.3},\"max\":{:.3}}}",
        s.min, s.p50, s.p95, s.max
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

// ============================================================================
// RAII isolation helpers (fresh temp dirs + child cleanup)
// ============================================================================

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let pid = std::process::id();
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create temp dir {}: {e}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn wait_success(&mut self, label: &str) -> Result<(), String> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let status = child
            .wait()
            .map_err(|e| format!("failed to wait for {label}: {e}"))?;
        if !status.success() {
            return Err(format!("{label} exited with status {status}"));
        }
        Ok(())
    }

    fn wait_status(&mut self, label: &str) -> Result<std::process::ExitStatus, String> {
        let Some(mut child) = self.child.take() else {
            return Err(format!("{label} already waited"));
        };
        child
            .wait()
            .map_err(|e| format!("failed to wait for {label}: {e}"))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ============================================================================
// Serialized Worker State Envelope (identical wire format for both mechanisms)
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
struct SandboxEntry {
    shard: u16,
    sequence: u64,
    warden_pid: u32,
    state: u8,
    expected_ping: u8,
    expected_pong: u8,
    epoch_token: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct WorkerStateEnvelope {
    worker_epoch: u64,
    entries: Vec<SandboxEntry>,
}

impl WorkerStateEnvelope {
    fn build(worker_epoch: u64, num_fds: usize) -> Self {
        let mut entries = Vec::with_capacity(num_fds);
        for i in 0..num_fds {
            entries.push(SandboxEntry {
                shard: (i % 16) as u16,
                sequence: 1000 + i as u64,
                warden_pid: 40_000 + i as u32,
                state: 1, // Running
                expected_ping: post_ping_byte(i),
                expected_pong: post_pong_byte(i),
                epoch_token: worker_epoch.wrapping_mul(31).wrapping_add(i as u64),
            });
        }
        Self {
            worker_epoch,
            entries,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let body_len = self.entries.len() * STATE_ENTRY_LEN;
        let mut out = Vec::with_capacity(STATE_HEADER_LEN + body_len);
        out.extend_from_slice(&STATE_MAGIC);
        out.extend_from_slice(&STATE_VERSION.to_le_bytes());
        out.extend_from_slice(&self.worker_epoch.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        let checksum_off = out.len();
        out.extend_from_slice(&0u64.to_le_bytes());

        for e in &self.entries {
            let start = out.len();
            out.extend_from_slice(&e.shard.to_le_bytes());
            out.extend_from_slice(&e.sequence.to_le_bytes());
            out.extend_from_slice(&e.warden_pid.to_le_bytes());
            out.push(e.state);
            out.push(e.expected_ping);
            out.push(e.expected_pong);
            out.push(0u8); // pad
            out.extend_from_slice(&e.epoch_token.to_le_bytes());
            // Deterministic metadata padding (control path hint / cgroup / lease metadata)
            while out.len() - start < STATE_ENTRY_LEN {
                out.push(((e.sequence as usize + out.len()) & 0xFF) as u8);
            }
        }

        let checksum = fnv1a64(&out[STATE_HEADER_LEN..]);
        out[checksum_off..checksum_off + 8].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    fn decode(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < STATE_HEADER_LEN {
            return Err(format!("state envelope truncated: {} bytes", buf.len()));
        }
        if buf[0..4] != STATE_MAGIC {
            return Err("invalid state envelope magic".into());
        }
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if version != STATE_VERSION {
            return Err(format!("unsupported state envelope version {version}"));
        }
        let worker_epoch = u64::from_le_bytes(buf[6..14].try_into().unwrap());
        let count = u32::from_le_bytes(buf[14..18].try_into().unwrap()) as usize;
        let expected_checksum = u64::from_le_bytes(buf[18..26].try_into().unwrap());
        let expected_len = STATE_HEADER_LEN
            .checked_add(
                count
                    .checked_mul(STATE_ENTRY_LEN)
                    .ok_or("entry len overflow")?,
            )
            .ok_or("envelope len overflow")?;
        if buf.len() != expected_len {
            return Err(format!(
                "state envelope length mismatch: got {}, expected {expected_len}",
                buf.len()
            ));
        }
        let actual_checksum = fnv1a64(&buf[STATE_HEADER_LEN..]);
        if actual_checksum != expected_checksum {
            return Err("state envelope checksum mismatch".into());
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let base = STATE_HEADER_LEN + i * STATE_ENTRY_LEN;
            let shard = u16::from_le_bytes([buf[base], buf[base + 1]]);
            let sequence = u64::from_le_bytes(buf[base + 2..base + 10].try_into().unwrap());
            let warden_pid = u32::from_le_bytes(buf[base + 10..base + 14].try_into().unwrap());
            let state = buf[base + 14];
            let expected_ping = buf[base + 15];
            let expected_pong = buf[base + 16];
            let epoch_token = u64::from_le_bytes(buf[base + 18..base + 26].try_into().unwrap());
            entries.push(SandboxEntry {
                shard,
                sequence,
                warden_pid,
                state,
                expected_ping,
                expected_pong,
                epoch_token,
            });
        }
        Ok(Self {
            worker_epoch,
            entries,
        })
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn pre_ping_byte(idx: usize) -> u8 {
    0xA0 | ((idx as u8) & 0x0F)
}

fn post_ping_byte(idx: usize) -> u8 {
    0x50 | ((idx as u8) & 0x0F)
}

fn post_pong_byte(idx: usize) -> u8 {
    0x60 | ((idx as u8) & 0x0F)
}

fn inflight_pattern(idx: usize, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for b in 0..len {
        out.push(
            ((idx
                .wrapping_mul(37)
                .wrapping_add(b.wrapping_mul(13))
                .wrapping_add(0xC3))
                & 0xFF) as u8,
        );
    }
    out
}

fn set_timeouts(sock: &UnixStream) -> Result<(), String> {
    sock.set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    sock.set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("set_write_timeout failed: {e}"))?;
    Ok(())
}

fn resolve_helper_bin(cfg_bin: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = cfg_bin {
        return Ok(p.to_path_buf());
    }
    env::current_exe().map_err(|e| format!("failed to resolve current_exe: {e}"))
}

fn host_label() -> String {
    let cpus = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    format!("{}/{} ({cpus} CPUs)", env::consts::OS, env::consts::ARCH)
}

// ============================================================================
// Public Benchmark Driver
// ============================================================================

/// Runs the full `SCM_RIGHTS` vs `execve+memfd` cutover comparison benchmark.
pub fn run_cutover_benchmark(cfg: &CutoverBenchConfig) -> Result<CutoverReport, String> {
    if cfg.fd_counts.is_empty() {
        return Err("--fds must specify at least one FD count".into());
    }
    if cfg.iters == 0 {
        return Err("--iters must be >= 1".into());
    }
    let helper_bin = resolve_helper_bin(cfg.helper_bin.as_deref())?;
    let mut rows = Vec::with_capacity(cfg.fd_counts.len());

    for &num_fds in &cfg.fd_counts {
        if num_fds == 0 {
            return Err("FD count must be >= 1".into());
        }
        // Unmeasured warm-up iterations for both mechanisms.
        for _ in 0..cfg.warmup {
            let _ = run_single_scm_cutover(&helper_bin, num_fds, 0)?;
            let _ = run_single_exec_cutover(&helper_bin, num_fds, 0)?;
        }

        let mut scm_totals = Vec::with_capacity(cfg.iters);
        let mut scm_quiesces = Vec::with_capacity(cfg.iters);
        let mut exec_totals = Vec::with_capacity(cfg.iters);
        let mut exec_quiesces = Vec::with_capacity(cfg.iters);
        let mut state_bytes = 0usize;
        let mut scm_batches = 0usize;

        // Interleave SCM_RIGHTS and execve iterations back-to-back so shared-host noise affects
        // both mechanisms equally.
        for _ in 0..cfg.iters {
            let scm = run_single_scm_cutover(&helper_bin, num_fds, 0)?;
            scm_totals.push(scm.total_cutover_ms);
            scm_quiesces.push(scm.quiesce_pause_us);
            state_bytes = scm.state_bytes;
            scm_batches = scm.scm_batches;

            let exec = run_single_exec_cutover(&helper_bin, num_fds, 0)?;
            exec_totals.push(exec.total_cutover_ms);
            exec_quiesces.push(exec.quiesce_pause_us);
        }

        rows.push(CutoverRow {
            fds: num_fds,
            scm_batches,
            state_bytes,
            scm_total_ms: LatencyStats::from_samples(&scm_totals)?,
            scm_quiesce_us: LatencyStats::from_samples(&scm_quiesces)?,
            scm_rollback_ready: true,
            exec_total_ms: LatencyStats::from_samples(&exec_totals)?,
            exec_quiesce_us: LatencyStats::from_samples(&exec_quiesces)?,
            exec_rollback_ready: false,
        });
    }

    Ok(CutoverReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host: host_label(),
        iters: cfg.iters,
        warmup: cfg.warmup,
        max_fds_per_scm_msg: MAX_FDS_PER_MSG,
        rows,
    })
}

// ============================================================================
// Mechanism 1: Side-by-side spawn + AF_UNIX SCM_RIGHTS handover
// ============================================================================

/// Runs a single side-by-side `SCM_RIGHTS` cutover measurement with `num_fds` active sockets.
///
/// If `inflight_bytes > 0`, the mock warden writes `inflight_bytes` deterministic bytes into each
/// socket right before cutover so Green proves lossless byte-stream continuity across the handover.
pub fn run_single_scm_cutover(
    helper_bin: &Path,
    num_fds: usize,
    inflight_bytes: usize,
) -> Result<SingleCutoverSample, String> {
    let tmp = TempDir::new("rvisor-cutover-scm")?;
    let sock_path = tmp.path().join("upgrade.sock");
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;

    let mut warden_socks = Vec::with_capacity(num_fds);
    let mut blue_socks = Vec::with_capacity(num_fds);
    for _ in 0..num_fds {
        let (w, b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        set_timeouts(&w)?;
        set_timeouts(&b)?;
        warden_socks.push(w);
        blue_socks.push(b);
    }

    // Pre-cutover liveness check (unmeasured): Blue <-> Warden exchange 1 byte on all N sockets.
    for i in 0..num_fds {
        let b = pre_ping_byte(i);
        blue_socks[i]
            .write_all(&[b])
            .map_err(|e| format!("pre-cutover blue write[{i}]: {e}"))?;
        let mut r = [0u8; 1];
        warden_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("pre-cutover warden read[{i}]: {e}"))?;
        if r[0] != b {
            return Err(format!("pre-cutover mismatch on fd {i}"));
        }
        warden_socks[i]
            .write_all(&[b ^ 0xFF])
            .map_err(|e| format!("pre-cutover warden echo[{i}]: {e}"))?;
        blue_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("pre-cutover blue echo read[{i}]: {e}"))?;
        if r[0] != (b ^ 0xFF) {
            return Err(format!("pre-cutover echo mismatch on fd {i}"));
        }
    }

    // Optional in-flight byte-stream continuity payload queued on warden side while Blue is frozen.
    if inflight_bytes > 0 {
        for (i, w) in warden_socks.iter_mut().enumerate() {
            let pat = inflight_pattern(i, inflight_bytes);
            w.write_all(&pat)
                .map_err(|e| format!("inflight write[{i}]: {e}"))?;
        }
    }

    let envelope = WorkerStateEnvelope::build(1, num_fds);
    let state_bytes = envelope.encode().len();
    let scm_batches = num_fds.div_ceil(MAX_FDS_PER_MSG);

    // Spawn the warden-side responder thread BEFORE starting the cutover timer so thread startup
    // is never included in `total_cutover_ms` or `quiesce_pause_us`.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let result: Result<(Duration, Duration), String> = thread::scope(|scope| {
        let warden_handle = scope.spawn(move || -> Result<Instant, String> {
            let _ = ready_tx.send(());
            for (i, w) in warden_socks.iter_mut().enumerate() {
                let mut ping = [0u8; 1];
                w.read_exact(&mut ping)
                    .map_err(|e| format!("scm warden post-ping read[{i}]: {e}"))?;
                let expected = post_ping_byte(i);
                if ping[0] != expected {
                    return Err(format!(
                        "scm post-ping mismatch on fd {i}: got 0x{:02x}, expected 0x{:02x}",
                        ping[0], expected
                    ));
                }
            }
            let first_ping_all = Instant::now();
            for (i, w) in warden_socks.iter_mut().enumerate() {
                w.write_all(&[post_pong_byte(i)])
                    .map_err(|e| format!("scm warden pong write[{i}]: {e}"))?;
            }
            Ok(first_ping_all)
        });
        ready_rx
            .recv()
            .map_err(|e| format!("warden thread start sync failed: {e}"))?;

        // === Measured cutover begins ===
        let t_total_start = Instant::now();

        let mut cmd = Command::new(helper_bin);
        cmd.arg("_cutover-scm-green")
            .arg("--sock")
            .arg(&sock_path)
            .arg("--fds")
            .arg(num_fds.to_string())
            .arg("--inflight-bytes")
            .arg(inflight_bytes.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn _cutover-scm-green: {e}"))?;
        let mut child_guard = ChildGuard::new(child);

        let (mut ctrl_sock, _) = listener
            .accept()
            .map_err(|e| format!("scm accept failed: {e}"))?;
        set_timeouts(&ctrl_sock)?;

        // Wait for Green READY while Blue is still live (zero blackout during spawn/ELF load).
        let mut ready_byte = [0u8; 1];
        ctrl_sock
            .read_exact(&mut ready_byte)
            .map_err(|e| format!("scm read READY failed: {e}"))?;
        if ready_byte[0] != CTRL_READY {
            return Err(format!("unexpected READY byte: 0x{:02x}", ready_byte[0]));
        }

        // === Quiesce blackout window begins: Blue freezes writes & transfers state + FDs ===
        let t_quiesce_start = Instant::now();
        let encoded = envelope.encode();
        let borrowed_fds: Vec<BorrowedFd<'_>> = blue_socks.iter().map(AsFd::as_fd).collect();
        send_all_fds(&ctrl_sock, &encoded, &borrowed_fds)
            .map_err(|e| format!("scm send_all_fds failed: {e}"))?;

        // Wait for Green ACK (Blue stays alive with `blue_socks` open until ACK!).
        let mut ack_byte = [0u8; 1];
        ctrl_sock
            .read_exact(&mut ack_byte)
            .map_err(|e| format!("scm read ACK failed: {e}"))?;
        if ack_byte[0] != CTRL_ACK {
            return Err(format!("unexpected ACK byte: 0x{:02x}", ack_byte[0]));
        }
        let t_total_end = Instant::now();

        let t_first_ping_all = warden_handle
            .join()
            .map_err(|_| "warden responder thread panicked".to_owned())??;

        child_guard.wait_success("_cutover-scm-green")?;

        let total = t_total_end.saturating_duration_since(t_total_start);
        let quiesce = t_first_ping_all.saturating_duration_since(t_quiesce_start);
        Ok((total, quiesce))
    });

    let (total, quiesce) = result?;
    Ok(SingleCutoverSample {
        total_cutover_ms: total.as_secs_f64() * 1_000.0,
        quiesce_pause_us: quiesce.as_secs_f64() * 1_000_000.0,
        state_bytes,
        scm_batches,
        rollback_ready: true,
    })
}

/// Verifies instant lossless rollback in the `SCM_RIGHTS` path when Green crashes before `ACK`.
pub fn verify_scm_rollback_on_green_crash(helper_bin: &Path, num_fds: usize) -> Result<(), String> {
    let tmp = TempDir::new("rvisor-cutover-rollback")?;
    let sock_path = tmp.path().join("upgrade.sock");
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;

    let mut warden_socks = Vec::with_capacity(num_fds);
    let mut blue_socks = Vec::with_capacity(num_fds);
    for _ in 0..num_fds {
        let (w, b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        set_timeouts(&w)?;
        set_timeouts(&b)?;
        warden_socks.push(w);
        blue_socks.push(b);
    }

    let mut cmd = Command::new(helper_bin);
    cmd.arg("_cutover-scm-green")
        .arg("--sock")
        .arg(&sock_path)
        .arg("--fds")
        .arg(num_fds.to_string())
        .arg("--crash-before-ack")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn crashing green helper: {e}"))?;
    let mut child_guard = ChildGuard::new(child);

    let (mut ctrl_sock, _) = listener
        .accept()
        .map_err(|e| format!("rollback accept failed: {e}"))?;
    set_timeouts(&ctrl_sock)?;

    let mut ready_byte = [0u8; 1];
    ctrl_sock
        .read_exact(&mut ready_byte)
        .map_err(|e| format!("rollback read READY failed: {e}"))?;
    if ready_byte[0] != CTRL_READY {
        return Err("unexpected READY byte in rollback test".into());
    }

    let envelope = WorkerStateEnvelope::build(2, num_fds);
    let encoded = envelope.encode();
    let borrowed_fds: Vec<BorrowedFd<'_>> = blue_socks.iter().map(AsFd::as_fd).collect();
    send_all_fds(&ctrl_sock, &encoded, &borrowed_fds)
        .map_err(|e| format!("rollback send_all_fds failed: {e}"))?;

    // Green crashes before ACK -> Blue MUST observe EOF / error reading ACK.
    let mut ack_byte = [0u8; 1];
    if ctrl_sock.read_exact(&mut ack_byte).is_ok() {
        return Err("expected EOF when Green crashed before ACK, but got a byte".into());
    }
    let status = child_guard.wait_status("_cutover-scm-green (crash)")?;
    if status.success() {
        return Err("expected crashing Green helper to exit non-zero".into());
    }

    // Blue immediately rolls back and resumes live traffic on its still-open `blue_socks`!
    for i in 0..num_fds {
        let ping = 0x70 | ((i as u8) & 0x0F);
        blue_socks[i]
            .write_all(&[ping])
            .map_err(|e| format!("rollback blue resume write[{i}]: {e}"))?;
        let mut r = [0u8; 1];
        warden_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("rollback warden read[{i}]: {e}"))?;
        if r[0] != ping {
            return Err(format!("rollback ping mismatch on fd {i}"));
        }
        warden_socks[i]
            .write_all(&[ping ^ 0xFF])
            .map_err(|e| format!("rollback warden echo[{i}]: {e}"))?;
        blue_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("rollback blue echo read[{i}]: {e}"))?;
        if r[0] != (ping ^ 0xFF) {
            return Err(format!("rollback echo mismatch on fd {i}"));
        }
    }
    Ok(())
}

// ============================================================================
// Mechanism 2: In-place execve + inherited FDs + memfd state envelope
// ============================================================================

/// Runs a single in-place `execve` + `memfd` cutover measurement with `num_fds` active sockets.
///
/// If `inflight_bytes > 0`, the mock warden queues `inflight_bytes` deterministic bytes into each
/// socket before triggering `execve` so Green proves lossless byte-stream continuity across `execve`.
pub fn run_single_exec_cutover(
    helper_bin: &Path,
    num_fds: usize,
    inflight_bytes: usize,
) -> Result<SingleCutoverSample, String> {
    let tmp = TempDir::new("rvisor-cutover-exec")?;
    let sock_path = tmp.path().join("sync.sock");
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;

    let mut warden_socks = Vec::with_capacity(num_fds);
    let mut worker_socks = Vec::with_capacity(num_fds);
    for _ in 0..num_fds {
        let (w, b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        set_timeouts(&w)?;
        set_timeouts(&b)?;
        warden_socks.push(w);
        worker_socks.push(b);
    }

    // Spawn Blue helper (unmeasured setup).
    let mut cmd = Command::new(helper_bin);
    cmd.arg("_cutover-exec-blue")
        .arg("--sock")
        .arg(&sock_path)
        .arg("--fds")
        .arg(num_fds.to_string())
        .arg("--inflight-bytes")
        .arg(inflight_bytes.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn _cutover-exec-blue: {e}"))?;
    let mut child_guard = ChildGuard::new(child);

    let (mut sync_sock, _) = listener
        .accept()
        .map_err(|e| format!("exec setup accept failed: {e}"))?;
    set_timeouts(&sync_sock)?;

    // Unmeasured setup: hand the N worker-side FDs to Blue so Blue holds the live sockets
    // independently of the harness (just like a running `rvisor-worker` before `execve`).
    {
        let borrowed: Vec<BorrowedFd<'_>> = worker_socks.iter().map(AsFd::as_fd).collect();
        send_all_fds(&sync_sock, b"SETUP", &borrowed)
            .map_err(|e| format!("exec setup send_all_fds failed: {e}"))?;
    }
    drop(worker_socks);

    // Pre-cutover liveness check (unmeasured): Blue <-> Warden exchange 1 byte on all N sockets.
    for (i, w) in warden_socks.iter_mut().enumerate() {
        let mut r = [0u8; 1];
        w.read_exact(&mut r)
            .map_err(|e| format!("exec pre-cutover warden read[{i}]: {e}"))?;
        let expected = pre_ping_byte(i);
        if r[0] != expected {
            return Err(format!("exec pre-cutover mismatch on fd {i}"));
        }
        w.write_all(&[expected ^ 0xFF])
            .map_err(|e| format!("exec pre-cutover warden echo[{i}]: {e}"))?;
    }

    // Wait for Blue PREPARED marker.
    let mut prep = [0u8; 1];
    sync_sock
        .read_exact(&mut prep)
        .map_err(|e| format!("exec read PREPARED failed: {e}"))?;
    if prep[0] != CTRL_PREPARED {
        return Err(format!("unexpected PREPARED byte: 0x{:02x}", prep[0]));
    }

    // Optional in-flight byte-stream continuity payload queued on warden side before execve.
    if inflight_bytes > 0 {
        for (i, w) in warden_socks.iter_mut().enumerate() {
            let pat = inflight_pattern(i, inflight_bytes);
            w.write_all(&pat)
                .map_err(|e| format!("exec inflight write[{i}]: {e}"))?;
        }
    }

    let state_bytes = WorkerStateEnvelope::build(1, num_fds).encode().len();

    // === Measured cutover & blackout window begin simultaneously ===
    // In-place `execve` replaces Blue before Green starts, so total cutover and blackout start
    // at the exact same instant.
    let t_start = Instant::now();
    sync_sock
        .write_all(&[CTRL_GO])
        .map_err(|e| format!("exec write GO failed: {e}"))?;

    // Wait for Green (post-execve) to send live post-cutover ping on all N FDs.
    for (i, w) in warden_socks.iter_mut().enumerate() {
        let mut ping = [0u8; 1];
        w.read_exact(&mut ping)
            .map_err(|e| format!("exec warden post-ping read[{i}]: {e}"))?;
        let expected = post_ping_byte(i);
        if ping[0] != expected {
            return Err(format!(
                "exec post-ping mismatch on fd {i}: got 0x{:02x}, expected 0x{:02x}",
                ping[0], expected
            ));
        }
    }
    let t_first_ping_all = Instant::now();

    // Reply with pong on all N FDs.
    for (i, w) in warden_socks.iter_mut().enumerate() {
        w.write_all(&[post_pong_byte(i)])
            .map_err(|e| format!("exec warden pong write[{i}]: {e}"))?;
    }

    // Wait for Green ACK on the inherited sync socket.
    let mut ack = [0u8; 1];
    sync_sock
        .read_exact(&mut ack)
        .map_err(|e| format!("exec read ACK failed: {e}"))?;
    if ack[0] != CTRL_ACK {
        return Err(format!("unexpected exec ACK byte: 0x{:02x}", ack[0]));
    }
    let t_total_end = Instant::now();

    child_guard.wait_success("_cutover-exec-green")?;

    let total = t_total_end.saturating_duration_since(t_start);
    let quiesce = t_first_ping_all.saturating_duration_since(t_start);
    Ok(SingleCutoverSample {
        total_cutover_ms: total.as_secs_f64() * 1_000.0,
        quiesce_pause_us: quiesce.as_secs_f64() * 1_000_000.0,
        state_bytes,
        scm_batches: 0,
        rollback_ready: false,
    })
}

// ============================================================================
// Internal Helper Subcommands (invoked by `rvisor-bench` spawning itself)
// ============================================================================

/// Internal helper `_cutover-scm-green`: connects to Blue, sends `READY`, receives state + `N` FDs
/// via `SCM_RIGHTS`, verifies state, exchanges live ping-pong on all `N` FDs, and sends `ACK`.
pub fn run_scm_green_helper(args: &[String]) -> Result<(), String> {
    let mut sock_path: Option<PathBuf> = None;
    let mut num_fds: usize = 0;
    let mut inflight_bytes: usize = 0;
    let mut crash_before_ack = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--sock" => {
                i += 1;
                sock_path = Some(PathBuf::from(args.get(i).ok_or("--sock requires a path")?));
            }
            "--fds" => {
                i += 1;
                num_fds = args
                    .get(i)
                    .ok_or("--fds requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --fds: {e}"))?;
            }
            "--inflight-bytes" => {
                i += 1;
                inflight_bytes = args
                    .get(i)
                    .ok_or("--inflight-bytes requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --inflight-bytes: {e}"))?;
            }
            "--crash-before-ack" => crash_before_ack = true,
            other => return Err(format!("unknown _cutover-scm-green arg: {other}")),
        }
        i += 1;
    }

    let sock_path = sock_path.ok_or("_cutover-scm-green requires --sock")?;
    let mut ctrl = UnixStream::connect(&sock_path)
        .map_err(|e| format!("green connect {} failed: {e}", sock_path.display()))?;
    set_timeouts(&ctrl)?;

    // Signal READY to Blue.
    ctrl.write_all(&[CTRL_READY])
        .map_err(|e| format!("green write READY failed: {e}"))?;

    // Receive serialized state envelope + all N FDs (chunked transparently by rvisor-ring).
    let max_payload = STATE_HEADER_LEN + num_fds * STATE_ENTRY_LEN + 1024;
    let (payload, fds) = recv_all_fds(&ctrl, max_payload, num_fds)
        .map_err(|e| format!("green recv_all_fds failed: {e}"))?;
    if fds.len() != num_fds {
        return Err(format!(
            "green received {} fds, expected {num_fds}",
            fds.len()
        ));
    }
    let envelope = WorkerStateEnvelope::decode(&payload)?;
    if envelope.entries.len() != num_fds {
        return Err(format!(
            "green envelope entries {} != expected {num_fds}",
            envelope.entries.len()
        ));
    }

    if crash_before_ack {
        // Simulate fatal startup failure before taking over traffic or ACKing Blue.
        std::process::exit(42);
    }

    let mut streams: Vec<UnixStream> = fds.into_iter().map(UnixStream::from).collect();
    for s in &streams {
        set_timeouts(s)?;
    }

    // Verify optional in-flight bytes queued before handover.
    if inflight_bytes > 0 {
        let mut buf = vec![0u8; inflight_bytes];
        for (idx, s) in streams.iter_mut().enumerate() {
            s.read_exact(&mut buf)
                .map_err(|e| format!("green scm inflight read[{idx}]: {e}"))?;
            let expected = inflight_pattern(idx, inflight_bytes);
            if buf != expected {
                return Err(format!(
                    "green scm inflight continuity mismatch on fd {idx}"
                ));
            }
        }
    }

    // Immediately send live post-cutover ping on all N FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let ping = envelope.entries[idx].expected_ping;
        s.write_all(&[ping])
            .map_err(|e| format!("green scm ping write[{idx}]: {e}"))?;
    }

    // Verify pong on all N FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let mut pong = [0u8; 1];
        s.read_exact(&mut pong)
            .map_err(|e| format!("green scm pong read[{idx}]: {e}"))?;
        let expected = envelope.entries[idx].expected_pong;
        if pong[0] != expected {
            return Err(format!(
                "green scm pong mismatch on fd {idx}: got 0x{:02x}, expected 0x{:02x}",
                pong[0], expected
            ));
        }
    }

    // Send ACK to Blue so Blue can retire.
    ctrl.write_all(&[CTRL_ACK])
        .map_err(|e| format!("green write ACK failed: {e}"))?;
    Ok(())
}

/// Internal helper `_cutover-exec-blue`: receives `N` worker sockets in unmeasured setup, verifies
/// pre-cutover liveness, then on `GO` serializes state into a `memfd`, clears `FD_CLOEXEC`, and
/// replaces itself in-place via `CommandExt::exec` into `_cutover-exec-green`.
pub fn run_exec_blue_helper(args: &[String]) -> Result<(), String> {
    let mut sock_path: Option<PathBuf> = None;
    let mut num_fds: usize = 0;
    let mut inflight_bytes: usize = 0;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--sock" => {
                i += 1;
                sock_path = Some(PathBuf::from(args.get(i).ok_or("--sock requires a path")?));
            }
            "--fds" => {
                i += 1;
                num_fds = args
                    .get(i)
                    .ok_or("--fds requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --fds: {e}"))?;
            }
            "--inflight-bytes" => {
                i += 1;
                inflight_bytes = args
                    .get(i)
                    .ok_or("--inflight-bytes requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --inflight-bytes: {e}"))?;
            }
            other => return Err(format!("unknown _cutover-exec-blue arg: {other}")),
        }
        i += 1;
    }

    let sock_path = sock_path.ok_or("_cutover-exec-blue requires --sock")?;
    let mut sync_sock = UnixStream::connect(&sock_path)
        .map_err(|e| format!("exec-blue connect {} failed: {e}", sock_path.display()))?;
    set_timeouts(&sync_sock)?;

    let (_setup_payload, fds) = recv_all_fds(&sync_sock, 64, num_fds)
        .map_err(|e| format!("exec-blue setup recv_all_fds failed: {e}"))?;
    if fds.len() != num_fds {
        return Err(format!(
            "exec-blue received {} fds, expected {num_fds}",
            fds.len()
        ));
    }
    let mut streams: Vec<UnixStream> = fds.into_iter().map(UnixStream::from).collect();
    for s in &streams {
        set_timeouts(s)?;
    }

    // Pre-cutover liveness check.
    for (idx, s) in streams.iter_mut().enumerate() {
        let ping = pre_ping_byte(idx);
        s.write_all(&[ping])
            .map_err(|e| format!("exec-blue pre-ping write[{idx}]: {e}"))?;
        let mut r = [0u8; 1];
        s.read_exact(&mut r)
            .map_err(|e| format!("exec-blue pre-pong read[{idx}]: {e}"))?;
        if r[0] != (ping ^ 0xFF) {
            return Err(format!("exec-blue pre-pong mismatch on fd {idx}"));
        }
    }

    // Tell harness we are prepared and wait for GO.
    sync_sock
        .write_all(&[CTRL_PREPARED])
        .map_err(|e| format!("exec-blue write PREPARED failed: {e}"))?;
    let mut go = [0u8; 1];
    sync_sock
        .read_exact(&mut go)
        .map_err(|e| format!("exec-blue read GO failed: {e}"))?;
    if go[0] != CTRL_GO {
        return Err(format!("exec-blue unexpected GO byte: 0x{:02x}", go[0]));
    }

    // === Inside measured blackout window ===
    // 1. Serialize identical state envelope into a Linux memfd.
    let envelope = WorkerStateEnvelope::build(1, num_fds);
    let encoded = envelope.encode();
    let memfd = MemfdRegion::create("rvisor-cutover-state", encoded.len())
        .map_err(|e| format!("exec-blue memfd create failed: {e}"))?;
    memfd
        .write_at(0, &encoded)
        .map_err(|e| format!("exec-blue memfd write_at failed: {e}"))?;

    // 2. Clear FD_CLOEXEC on memfd, sync_sock, and all N worker sockets so they survive execve.
    fcntl_setfd(&memfd, FdFlags::empty())
        .map_err(|e| format!("exec-blue clear CLOEXEC on memfd failed: {e}"))?;
    fcntl_setfd(&sync_sock, FdFlags::empty())
        .map_err(|e| format!("exec-blue clear CLOEXEC on sync_sock failed: {e}"))?;
    let mut fd_list = String::with_capacity(num_fds * 4);
    for (idx, s) in streams.iter().enumerate() {
        fcntl_setfd(s, FdFlags::empty())
            .map_err(|e| format!("exec-blue clear CLOEXEC on fd[{idx}] failed: {e}"))?;
        if idx > 0 {
            fd_list.push(',');
        }
        let _ = write!(fd_list, "{}", s.as_raw_fd());
    }

    // 3. Replace ourselves in-place with `_cutover-exec-green` via safe `CommandExt::exec`.
    let self_exe = env::current_exe().map_err(|e| format!("exec-blue current_exe failed: {e}"))?;
    let mut cmd = Command::new(self_exe);
    cmd.arg("_cutover-exec-green")
        .arg("--memfd")
        .arg(memfd.as_fd().as_raw_fd().to_string())
        .arg("--memfd-len")
        .arg(encoded.len().to_string())
        .arg("--sync-fd")
        .arg(sync_sock.as_raw_fd().to_string())
        .arg("--fd-list")
        .arg(fd_list)
        .arg("--inflight-bytes")
        .arg(inflight_bytes.to_string());

    let err = cmd.exec();
    Err(format!("CommandExt::exec failed: {err}"))
}

/// Internal helper `_cutover-exec-green`: adopts the inherited `memfd`, `sync_fd`, and `N` worker
/// sockets after `execve`, parses and verifies the state envelope, exchanges live ping-pong on all
/// `N` sockets, and sends `ACK`.
pub fn run_exec_green_helper(args: &[String]) -> Result<(), String> {
    let mut memfd_raw: Option<RawFd> = None;
    let mut memfd_len: usize = 0;
    let mut sync_raw: Option<RawFd> = None;
    let mut fd_list_raw: Option<String> = None;
    let mut inflight_bytes: usize = 0;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--memfd" => {
                i += 1;
                memfd_raw = Some(
                    args.get(i)
                        .ok_or("--memfd requires an fd")?
                        .parse()
                        .map_err(|e| format!("invalid --memfd: {e}"))?,
                );
            }
            "--memfd-len" => {
                i += 1;
                memfd_len = args
                    .get(i)
                    .ok_or("--memfd-len requires a length")?
                    .parse()
                    .map_err(|e| format!("invalid --memfd-len: {e}"))?;
            }
            "--sync-fd" => {
                i += 1;
                sync_raw = Some(
                    args.get(i)
                        .ok_or("--sync-fd requires an fd")?
                        .parse()
                        .map_err(|e| format!("invalid --sync-fd: {e}"))?,
                );
            }
            "--fd-list" => {
                i += 1;
                fd_list_raw = Some(args.get(i).ok_or("--fd-list requires a list")?.clone());
            }
            "--inflight-bytes" => {
                i += 1;
                inflight_bytes = args
                    .get(i)
                    .ok_or("--inflight-bytes requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --inflight-bytes: {e}"))?;
            }
            other => return Err(format!("unknown _cutover-exec-green arg: {other}")),
        }
        i += 1;
    }

    let memfd_raw = memfd_raw.ok_or("_cutover-exec-green requires --memfd")?;
    let sync_raw = sync_raw.ok_or("_cutover-exec-green requires --sync-fd")?;
    let fd_list_raw = fd_list_raw.ok_or("_cutover-exec-green requires --fd-list")?;

    let mut raw_fds = Vec::new();
    for tok in fd_list_raw.split(',') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let fd: RawFd = tok
            .parse()
            .map_err(|e| format!("invalid fd in --fd-list `{tok}`: {e}"))?;
        raw_fds.push(fd);
    }

    // Adopt inherited FDs safely (zero unsafe!) using Linux `pidfd_open(self) + pidfd_getfd`.
    let (memfd_owned, sync_owned, worker_owned) =
        adopt_inherited_fds(memfd_raw, sync_raw, &raw_fds)?;

    let memfd = MemfdRegion::from_fd(memfd_owned)
        .map_err(|e| format!("exec-green MemfdRegion::from_fd failed: {e}"))?;
    let payload = memfd
        .read_at_private(0, memfd_len)
        .map_err(|e| format!("exec-green memfd read_at_private failed: {e}"))?;
    drop(memfd);

    let envelope = WorkerStateEnvelope::decode(&payload)?;
    if envelope.entries.len() != worker_owned.len() {
        return Err(format!(
            "exec-green envelope entries {} != inherited fds {}",
            envelope.entries.len(),
            worker_owned.len()
        ));
    }

    let mut sync_sock = UnixStream::from(sync_owned);
    set_timeouts(&sync_sock)?;
    let mut streams: Vec<UnixStream> = worker_owned.into_iter().map(UnixStream::from).collect();
    for s in &streams {
        set_timeouts(s)?;
    }

    // Verify optional in-flight bytes queued before execve.
    if inflight_bytes > 0 {
        let mut buf = vec![0u8; inflight_bytes];
        for (idx, s) in streams.iter_mut().enumerate() {
            s.read_exact(&mut buf)
                .map_err(|e| format!("exec-green inflight read[{idx}]: {e}"))?;
            let expected = inflight_pattern(idx, inflight_bytes);
            if buf != expected {
                return Err(format!(
                    "exec-green inflight continuity mismatch on fd {idx}"
                ));
            }
        }
    }

    // Immediately send live post-cutover ping on all N inherited FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let ping = envelope.entries[idx].expected_ping;
        s.write_all(&[ping])
            .map_err(|e| format!("exec-green ping write[{idx}]: {e}"))?;
    }

    // Verify pong on all N FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let mut pong = [0u8; 1];
        s.read_exact(&mut pong)
            .map_err(|e| format!("exec-green pong read[{idx}]: {e}"))?;
        let expected = envelope.entries[idx].expected_pong;
        if pong[0] != expected {
            return Err(format!(
                "exec-green pong mismatch on fd {idx}: got 0x{:02x}, expected 0x{:02x}",
                pong[0], expected
            ));
        }
    }

    // Send ACK on inherited sync socket.
    sync_sock
        .write_all(&[CTRL_ACK])
        .map_err(|e| format!("exec-green write ACK failed: {e}"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn adopt_inherited_fds(
    memfd_raw: RawFd,
    sync_raw: RawFd,
    worker_raws: &[RawFd],
) -> Result<(OwnedFd, OwnedFd, Vec<OwnedFd>), String> {
    use rustix::process::{PidfdFlags, PidfdGetfdFlags, getpid, pidfd_getfd, pidfd_open};

    let self_pidfd = pidfd_open(getpid(), PidfdFlags::empty())
        .map_err(|e| format!("pidfd_open(self) failed: {e}"))?;
    let memfd = pidfd_getfd(&self_pidfd, memfd_raw, PidfdGetfdFlags::empty())
        .map_err(|e| format!("pidfd_getfd(memfd={memfd_raw}) failed: {e}"))?;
    let sync = pidfd_getfd(&self_pidfd, sync_raw, PidfdGetfdFlags::empty())
        .map_err(|e| format!("pidfd_getfd(sync={sync_raw}) failed: {e}"))?;
    let mut workers = Vec::with_capacity(worker_raws.len());
    for &raw in worker_raws {
        let owned = pidfd_getfd(&self_pidfd, raw, PidfdGetfdFlags::empty())
            .map_err(|e| format!("pidfd_getfd(worker={raw}) failed: {e}"))?;
        workers.push(owned);
    }
    Ok((memfd, sync, workers))
}

#[cfg(not(target_os = "linux"))]
fn adopt_inherited_fds(
    _memfd_raw: RawFd,
    _sync_raw: RawFd,
    _worker_raws: &[RawFd],
) -> Result<(OwnedFd, OwnedFd, Vec<OwnedFd>), String> {
    Err("execve inherited-FD adoption without unsafe requires Linux pidfd_getfd".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_envelope_roundtrip_and_checksum() {
        let env = WorkerStateEnvelope::build(42, 17);
        let bytes = env.encode();
        assert_eq!(bytes.len(), STATE_HEADER_LEN + 17 * STATE_ENTRY_LEN);
        let decoded = WorkerStateEnvelope::decode(&bytes).expect("decode should succeed");
        assert_eq!(decoded, env);

        let mut corrupted = bytes.clone();
        corrupted[STATE_HEADER_LEN + 3] ^= 0x01;
        assert!(WorkerStateEnvelope::decode(&corrupted).is_err());
    }

    #[test]
    fn latency_stats_percentiles() {
        let stats = LatencyStats::from_samples(&[10.0, 2.0, 4.0, 8.0, 6.0]).unwrap();
        assert_eq!(stats.min, 2.0);
        assert_eq!(stats.p50, 6.0);
        assert_eq!(stats.p95, 10.0);
        assert_eq!(stats.max, 10.0);
    }
}
