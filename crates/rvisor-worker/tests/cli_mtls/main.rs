#![forbid(unsafe_code)]

//! Black-box CLI mTLS 1.3, `SIGHUP` zero-downtime leaf rotation, and
//! `--upgrade-handover-sock` integration tests for `rvisor-worker` (Phase 3B.4).

#[cfg(unix)]
mod handover_sock;
mod harness;
#[cfg(unix)]
mod mtls_rotation;
mod negative_cases;
