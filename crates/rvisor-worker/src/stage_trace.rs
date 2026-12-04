//! Opt-in create-path stage timestamps for `cargo xtask bench create`.
//!
//! When `RVISOR_STAGE_TRACE` names a file, [`emit`] appends one line
//! `<stage> <job_id> <unix_ns>` per call. Timestamps are `CLOCK_REALTIME`
//! (`SystemTime`) so processes on one host share a clock. Unset, each call is one
//! `OnceLock` load. Same format as `rvisor_infra_log::stage_trace`.
//!
//! Note: `rvisor-infra-log` is a dev-only dependency of `rvisor-worker`, so this
//! tiny helper stays local for now; moving `stage_trace` into `rvisor-common` is
//! a straightforward follow-up if more runtime crates adopt it.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::JobId;

pub const ENV: &str = "RVISOR_STAGE_TRACE";

fn sink() -> Option<&'static File> {
    static SINK: OnceLock<Option<File>> = OnceLock::new();
    SINK.get_or_init(|| {
        let path = std::env::var_os(ENV)?;
        OpenOptions::new().create(true).append(true).open(path).ok()
    })
    .as_ref()
}

/// Current timestamp if tracing is enabled, else `0`.
pub fn stamp() -> u64 {
    if sink().is_none() {
        return 0;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

pub fn emit(stage: &str, job: JobId) {
    emit_at(stage, job, stamp());
}

pub fn emit_at(stage: &str, job: JobId, unix_ns: u64) {
    if let Some(mut file) = sink() {
        let line = format!("{stage} {} {unix_ns}\n", job);
        let _ = file.write_all(line.as_bytes());
    }
}
