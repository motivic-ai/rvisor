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

mod exec_memfd;
mod harness;
mod report;
mod scm;
#[cfg(test)]
mod tests;

use rvisor_ring::MAX_FDS_PER_MSG;

use harness::{host_label, resolve_helper_bin};

pub use exec_memfd::{run_exec_blue_helper, run_exec_green_helper, run_single_exec_cutover};
pub use report::{
    CutoverBenchConfig, CutoverReport, CutoverRow, DEFAULT_FD_COUNTS, DEFAULT_ITERS,
    DEFAULT_WARMUP, LatencyStats, SingleCutoverSample,
};
pub use scm::{run_scm_green_helper, run_single_scm_cutover, verify_scm_rollback_on_green_crash};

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
