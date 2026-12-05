//! Scheduler server (`SchedulerServer`), colocated/remote log poller, placement loop,
//! worker connection sessions, and exit pipeline.

mod accept;
mod config;
mod exit_pipeline;
mod loops;
mod server;
mod session;
mod shared;
mod state;

use std::fs::File;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::LogMtlsConnector;
use rvisor_protocol::{
    Attempt, BlobId, CreateMode, JobCreateRequest, JobId, JobKind, JobLimits, JobRuntime,
    PlacementEpoch, SpawnItem, SpawnMode, SpawnSource,
};

use config::validate_create_request_for_placement;
pub use config::{
    CancelPlacementOutcome, LogMode, RefusalKind, SchedulerConfig, SpawnBuildError,
    UnsupportedJobKind, validate_schedulable_kind,
};
pub use server::SchedulerServer;
pub use shared::JobActivitySink;

#[cfg(test)]
#[allow(unused_imports)]
use crate::diagnostics::Diagnostics;
#[cfg(test)]
#[allow(unused_imports)]
use crate::diagnostics::write_lines;
#[cfg(test)]
#[allow(unused_imports)]
use crate::log_handle::LogHandle;
#[cfg(test)]
#[allow(unused_imports)]
use crate::log_handle::RemoteLogHandle;
#[cfg(test)]
#[allow(unused_imports)]
use crate::plugin::{PluginHost, PluginHostConfig};
#[cfg(test)]
#[allow(unused_imports)]
use crate::table::DEFAULT_JOIN_SHAPE_CLASS;
#[cfg(test)]
#[allow(unused_imports)]
use crate::table::{WorkerHostMeta, WorkerLocality, WorkerRow, WorkerTable};
#[cfg(test)]
#[allow(unused_imports)]
use crate::wire::WorkerOutbound;
#[cfg(test)]
#[allow(unused_imports)]
use accept::*;
#[cfg(test)]
#[allow(unused_imports)]
use config::*;
#[cfg(test)]
#[allow(unused_imports)]
use exit_pipeline::*;
#[cfg(test)]
#[allow(unused_imports)]
use loops::*;
#[cfg(test)]
#[allow(unused_imports)]
use rvisor_infra_log::{ShardLog, SharedShardLog};
#[cfg(test)]
#[allow(unused_imports)]
use rvisor_protocol::{
    AdmitDecision, ExitReason, ExitRecord, ExitReport, FrameHeader, HostProbe, JoinResponse,
    LeaderTerm, LeaseRenewRequest, LeaseTerm, PlacementRecord, ReadyOutcome, RefusalReason,
    SpawnAdmitReply, SpawnReadyEvent, TerminateResponse, WorkerId, WorkerMessage,
};
#[cfg(test)]
#[allow(unused_imports)]
use server::*;
#[cfg(test)]
#[allow(unused_imports)]
use session::*;
#[cfg(test)]
#[allow(unused_imports)]
use shared::*;
#[cfg(test)]
#[allow(unused_imports)]
use state::*;
#[cfg(test)]
#[allow(unused_imports)]
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(test)]
#[allow(unused_imports)]
use std::io::Write;
#[cfg(test)]
#[allow(unused_imports)]
use std::net::Shutdown;
#[cfg(test)]
#[allow(unused_imports)]
use std::net::TcpStream;
#[cfg(test)]
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
#[cfg(test)]
#[allow(unused_imports)]
use std::sync::{Arc, Condvar, Mutex, mpsc};
#[cfg(test)]
#[allow(unused_imports)]
use std::thread;
#[cfg(test)]
#[allow(unused_imports)]
use std::time::Instant;

/// Default monotonic worker lease duration (30 seconds).
pub const DEFAULT_LEASE_DURATION_MS: u64 = 30_000;

/// Maximum permitted monotonic worker lease duration (365 days), ensuring
/// `Instant::now().checked_add(...)` never overflows into an unbounded lease.
pub const MAX_LEASE_DURATION_MS: u64 = 365 * 24 * 3600 * 1000;

/// Default monotonic worker fence margin (5 seconds, strictly shorter than lease).
pub const DEFAULT_FENCE_MARGIN_MS: u64 = 5_000;

/// Default worker telemetry cadence advertised in [`JoinResponse`].
pub const DEFAULT_TELEMETRY_INTERVAL_MS: u32 = 5_000;

/// Default upper bound on concurrent accepted TCP connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Maximum number of [`SpawnItem`]s packed into a single [`SpawnBatch`] frame
/// so large backlogs never exceed [`rvisor_protocol::MAX_FRAME_PAYLOAD_LEN`].
pub const MAX_SPAWN_BATCH_ITEMS: usize = 1024;
/// Maximum outstanding exits and terminate replies per session.
pub(super) const MAX_EXIT_BATCH: usize = if cfg!(test) { 8 } else { 1024 };
/// The frame types a session reads past without finishing its submitted exits. `WorkerMessage`
/// keeps its wire numbers private; a test compares these with encoded frames.
pub(super) const EXIT_REPORT: u16 = 12;
pub(super) const TERMINATE_RESPONSE: u16 = 9;

pub(super) const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
pub(super) const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const EMBEDDED_POLL_WAIT_MS: u64 = 500;
pub(super) const REMOTE_POLL_WAIT_MS: u64 = 50;
pub(super) const MAX_REMEMBERED_IDENTITIES: usize = 16_384;
/// The bytes of worker frames that may wait for session threads, over every connection the
/// scheduler accepts: a connection's share is this over `max_connections`, 16 MiB at the
/// default. While a worker's queued frames fit its share its reader goes on reading, so a
/// renewal does not wait for the session thread through a burst of reports that long. An empty
/// queue takes one frame larger than the share, so a connection holds at most the larger of
/// its share and one frame.
pub(super) const SESSION_BACKLOG_TOTAL_BYTES: usize = 4 << 30;
/// A wait this long on the path of a lease renewal is logged. A worker renews half way through
/// its lease, so a few of these in a row are a worker that fences itself.
pub(super) const SLOW_RENEWAL_PATH: Duration = Duration::from_secs(1);
/// Maximum number of refused job entries retained for [`SchedulerServer::refused_job_reason`]
/// lookups so long-lived schedulers never grow memory unboundedly on repeated invalid creates.
pub const MAX_REFUSED_JOBS_HISTORY: usize = 16_384;
pub(super) const INITIAL_RETRY_BACKOFF_MS: u64 = 10;
/// Pause after a batch fill that placed nothing, so an unplaceable backlog head is not offered
/// to the plugin on every pass.
pub(super) const BATCH_FILL_BACKOFF: Duration = Duration::from_millis(100);
pub(super) const MAX_RETRY_BACKOFF_MS: u64 = 1_000;
/// Maximum number of scheduler-written exits queued for log retry (`Issue #523`).
pub(super) const MAX_PENDING_EXITS: usize = 16_384;
/// Default initial backoff for a transient worker exclusion (250 ms, `Issue #521`).
pub(super) const DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS: u64 = 250;
/// Default maximum backoff for a transient worker exclusion (5 s, `Issue #521`).
pub(super) const DEFAULT_EXCLUSION_MAX_BACKOFF_MS: u64 = 5_000;
/// Default upper bound on waiting while every live worker is excluded (30 s, `Issue #521`).
pub(super) const DEFAULT_ALL_EXCLUDED_TIMEOUT_MS: u64 = 30_000;

/// Build a worker [`SpawnItem`] from a [`JobCreateRequest`], refusing any
/// unsupported [`JobKind`] or malformed image build request by name before dispatch.
pub fn build_spawn_item(
    job_id: JobId,
    req: &JobCreateRequest,
    attempt: Attempt,
    epoch: PlacementEpoch,
) -> Result<SpawnItem, SpawnBuildError> {
    validate_create_request_for_placement(req)?;

    let (source, mode) = match req.kind {
        JobKind::ImageBuild => (
            SpawnSource::ImageBuild {
                spec: BlobId::new(req.blob_tag, req.spec_digest),
            },
            SpawnMode::Clone,
        ),
        JobKind::Sandbox | JobKind::Function => {
            let spec_blob = if req.spec_digest != [0u8; 32] {
                BlobId::new(req.blob_tag, req.spec_digest)
            } else {
                BlobId::ZERO
            };
            let source = match req.runtime {
                JobRuntime::Bare => SpawnSource::Bare { spec: spec_blob },
                JobRuntime::Rvisor | JobRuntime::Vivid if req.manifest_digest != [0u8; 32] => {
                    SpawnSource::Manifest {
                        manifest: BlobId::new(req.blob_tag, req.manifest_digest),
                        spec: spec_blob,
                    }
                }
                JobRuntime::Rvisor | JobRuntime::Vivid => SpawnSource::ColdBoot { spec: spec_blob },
            };
            let mode = match req.flags.mode() {
                CreateMode::Create => SpawnMode::Clone,
                CreateMode::Resume => SpawnMode::Resume,
            };
            (source, mode)
        }
        kind @ JobKind::Workflow => {
            return Err(SpawnBuildError::UnsupportedJobKind(
                UnsupportedJobKind::new(kind),
            ));
        }
    };

    Ok(SpawnItem {
        gpu_count: req.gpu_count,
        gpu_kind: req.gpu_kind,
        request_id: req.request_id,
        job_id,
        attempt,
        epoch,
        source,
        mode,
        runtime: req.runtime,
        limits: JobLimits {
            cpu_millis: req.cpu_millis,
            memory_mib: req.memory_mib,
        },
        deadline_unix_ms: req.deadline_unix_ms,
        tenant_id: req.tenant_id,
        environment_id: req.environment_id,
        mesh_ids: req.mesh_ids,
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    })
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn bind_tcp_fast(addr: &str) -> io::Result<TcpListener> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpListener::bind(sock)
    } else {
        TcpListener::bind(addr)
    }
}

/// Read 32 bytes of cryptographic entropy from `/dev/urandom`, failing closed
/// if the OS entropy source cannot be opened, read, or returns all zeros.
fn generate_tunnel_key() -> io::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    let mut urandom = File::open("/dev/urandom")?;
    urandom.read_exact(&mut key)?;
    if key == [0u8; 32] {
        return Err(io::Error::other(
            "OS entropy source returned an all-zero tunnel key",
        ));
    }
    Ok(key)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;
