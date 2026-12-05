//! Join scoreboard reporting the three headline metrics and per-phase breakdown
//! for bringing a fresh worker from shell access to first accepted job and first
//! interactive job.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, FrameHeader, HashAlgorithm, JobId,
    JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PlacementEpoch, SpawnBatch,
    SpawnItem, SpawnMode, SpawnSource, WorkerMessage, negotiate_protocol_version,
};

use crate::drain::{ChildGuard, escape_json, extract_json_f64, extract_json_object, write_atomic};

/// Target budget for shell-to-first-accept excluding bundle download time.
pub const SHELL_TO_FIRST_ACCEPT_TARGET_MS: u64 = 1_000;

/// Mode / target of a join scoreboard run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JoinTarget {
    /// Local loopback control plane and local worker bundle.
    Local,
    /// Remote machine reached over SSH.
    Ssh(String),
}

impl JoinTarget {
    pub fn label(&self) -> String {
        match self {
            Self::Local => "local".to_owned(),
            Self::Ssh(host) => format!("ssh:{host}"),
        }
    }
}

/// Measurement status of a single scoreboard phase or headline metric.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhaseStatus {
    /// Measured wall-clock duration.
    Measured(Duration),
    /// Phase could not be measured yet because a dependency is not implemented.
    Pending(&'static str),
    /// Phase intentionally skipped for this target (e.g. download on local target).
    Skipped(&'static str),
}

impl PhaseStatus {
    pub fn display_value(&self) -> String {
        match self {
            Self::Measured(d) => format!("{:.2} ms", d.as_secs_f64() * 1000.0),
            Self::Pending(reason) => format!("pending ({reason})"),
            Self::Skipped(reason) => format!("skipped ({reason})"),
        }
    }

    pub fn json_value(&self) -> String {
        match self {
            Self::Measured(d) => format!(
                "{{\"status\":\"measured\",\"ms\":{:.3}}}",
                d.as_secs_f64() * 1000.0
            ),
            Self::Pending(reason) => {
                format!(
                    "{{\"status\":\"pending\",\"reason\":\"{}\"}}",
                    escape_json(reason)
                )
            }
            Self::Skipped(reason) => {
                format!(
                    "{{\"status\":\"skipped\",\"reason\":\"{}\"}}",
                    escape_json(reason)
                )
            }
        }
    }
}

/// One named phase of the worker join path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinPhase {
    pub id: &'static str,
    pub description: &'static str,
    pub status: PhaseStatus,
}

/// Complete join scoreboard report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinReport {
    pub binary_version: String,
    pub target: JoinTarget,
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub download: PhaseStatus,
    pub shell_to_first_accept: PhaseStatus,
    pub shell_to_first_interactive: PhaseStatus,
    pub phases: Vec<JoinPhase>,
}

impl JoinReport {
    /// Produce the step-0 skeleton report listing every tracked join phase
    /// while worker (`N4`) and control-plane (`N1..N3`) daemons are still stubs.
    pub fn unimplemented_skeleton(target: JoinTarget) -> Self {
        let download_status = match target {
            JoinTarget::Local => PhaseStatus::Skipped("local binary"),
            JoinTarget::Ssh(_) => {
                PhaseStatus::Pending("worker bundle streaming not yet implemented (N4)")
            }
        };
        let host_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        Self {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            target,
            host_os: std::env::consts::OS,
            host_arch: std::env::consts::ARCH,
            host_cpus,
            download: download_status.clone(),
            shell_to_first_accept: PhaseStatus::Pending(
                "requires worker (N4) and control plane (N1-N3)",
            ),
            shell_to_first_interactive: PhaseStatus::Pending(
                "requires worker (N4), control plane (N1-N3), and warden (R8)",
            ),
            phases: vec![
                JoinPhase {
                    id: "bundle_transfer",
                    description: "Download or stream single static worker bundle",
                    status: download_status,
                },
                JoinPhase {
                    id: "start_and_host_probe",
                    description: "Start worker process and probe CPU/KVM/memory/kernel/GPUs",
                    status: PhaseStatus::Pending("worker bundle not yet implemented (N4)"),
                },
                JoinPhase {
                    id: "join_rpc_round_trip",
                    description: "Single-round-trip join RPC (identity -> worker id, lease, keys, config)",
                    status: PhaseStatus::Pending(
                        "worker/scheduler join not yet implemented (N3, N4)",
                    ),
                },
                JoinPhase {
                    id: "membership_commit",
                    description: "Commit worker record in membership/control plane",
                    status: PhaseStatus::Pending(
                        "control-plane join commit not yet implemented (N3)",
                    ),
                },
                JoinPhase {
                    id: "scheduler_push",
                    description: "Push joined worker immediately to scheduler worker table",
                    status: PhaseStatus::Pending("scheduler worker table not yet implemented (N3)"),
                },
                JoinPhase {
                    id: "first_spawn_accept",
                    description: "Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted",
                    status: PhaseStatus::Pending("spawn push/admit not yet implemented (N3, N4)"),
                },
                JoinPhase {
                    id: "first_job_interactive",
                    description: "Emit SpawnReadyEvent::Ready (warden control socket accepting exec)",
                    status: PhaseStatus::Pending(
                        "warden cold-boot ready path not yet implemented (R8, N4)",
                    ),
                },
            ],
        }
    }

    /// Format a human-readable scoreboard table.
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor join scoreboard ===\n");
        out.push_str(&format!(
            "target: {} | host: {}/{} ({} CPUs) | binary_version: {}\n",
            self.target.label(),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.binary_version
        ));
        out.push_str("\nHeadline metrics:\n");
        out.push_str(&format!(
            "  download_time               : {}\n",
            self.download.display_value()
        ));
        out.push_str(&format!(
            "  shell_to_first_accept       : {}  (target: < {} ms)\n",
            self.shell_to_first_accept.display_value(),
            SHELL_TO_FIRST_ACCEPT_TARGET_MS
        ));
        out.push_str(&format!(
            "  shell_to_first_interactive  : {}\n",
            self.shell_to_first_interactive.display_value()
        ));
        out.push_str("\nPhase breakdown:\n");
        for (idx, phase) in self.phases.iter().enumerate() {
            out.push_str(&format!(
                "  {}. {:<26} : {}  -- {}\n",
                idx + 1,
                phase.id,
                phase.status.display_value(),
                phase.description
            ));
        }
        out
    }

    /// Format a machine-readable JSON representation without external crates.
    pub fn format_json(&self) -> String {
        let phases_json: Vec<String> = self
            .phases
            .iter()
            .map(|p| {
                format!(
                    "{{\"id\":\"{}\",\"description\":\"{}\",\"result\":{}}}",
                    escape_json(p.id),
                    escape_json(p.description),
                    p.status.json_value()
                )
            })
            .collect();
        format!(
            "{{\"scoreboard\":\"join\",\"binary_version\":\"{}\",\"target\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"target_shell_to_first_accept_ms\":{},\"metrics\":{{\"download\":{},\"shell_to_first_accept\":{},\"shell_to_first_interactive\":{}}},\"phases\":[{}]}}",
            escape_json(&self.binary_version),
            escape_json(&self.target.label()),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            SHELL_TO_FIRST_ACCEPT_TARGET_MS,
            self.download.json_value(),
            self.shell_to_first_accept.json_value(),
            self.shell_to_first_interactive.json_value(),
            phases_json.join(",")
        )
    }

    /// Save this join scoreboard atomically to `path` as JSON.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }

    /// Compare measured join metrics against a saved baseline JSON file.
    pub fn compare_baseline_file(&self, baseline_path: &Path) -> Result<String, String> {
        let raw = fs::read_to_string(baseline_path).map_err(|e| {
            format!(
                "failed to read join baseline `{}`: {e}",
                baseline_path.display()
            )
        })?;
        let metrics_obj = extract_json_object(&raw, "\"metrics\":")
            .ok_or_else(|| "baseline JSON missing `metrics` object".to_owned())?;
        let accept_obj = extract_json_object(metrics_obj, "\"shell_to_first_accept\":")
            .ok_or_else(|| "baseline JSON missing `metrics.shell_to_first_accept`".to_owned())?;
        if !accept_obj.contains("\"status\":\"measured\"") {
            return Err(format!(
                "join baseline `{}` has unmeasured `shell_to_first_accept` (pending/skipped); cannot compare",
                baseline_path.display()
            ));
        }

        let mut out = format!(
            "--- Join Comparison vs Baseline ({}) ---\n",
            baseline_path.display()
        );
        if let PhaseStatus::Measured(cur) = self.shell_to_first_accept {
            let cur_ms = cur.as_secs_f64() * 1000.0;
            let base_ms = extract_json_f64(accept_obj, "\"ms\":").ok_or_else(|| {
                "baseline JSON `shell_to_first_accept` missing numeric `ms`".to_owned()
            })?;
            let pct = if base_ms > 0.0 {
                ((cur_ms - base_ms) / base_ms) * 100.0
            } else {
                0.0
            };
            out.push_str(&format!(
                "  shell_to_first_accept : {cur_ms:.3} ms vs {base_ms:.3} ms ({:+.3} ms / {:+.1}%)\n",
                cur_ms - base_ms,
                pct
            ));
        }
        Ok(out)
    }

    /// Run a live local loopback join measurement spawning `rvisor-bench null-worker`
    /// (from the current executable) against an in-process ephemeral control-plane mock,
    /// measuring real `Command::spawn` -> `JoinRequest`/`JoinResponse` -> first `SpawnBatch`
    /// -> `SpawnAdmitReply::Admitted` -> `SpawnReadyEvent`.
    pub fn measure_local_null_worker() -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("failed to bind ephemeral control-plane mock: {e}"))?;
        let cp_addr = listener
            .local_addr()
            .map_err(|e| format!("failed to read mock listener addr: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel::<Result<LiveJoinTimings, String>>();
        let server_thread = thread::spawn(move || {
            let res = run_mock_join_cp(listener, &stop_server);
            let _ = tx.send(res);
        });
        struct ServerJoinGuard {
            stop: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }
        impl Drop for ServerJoinGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let _server_guard = ServerJoinGuard {
            stop,
            handle: Some(server_thread),
        };

        let exe = std::env::current_exe()
            .map_err(|e| format!("failed to locate current rvisor-bench executable: {e}"))?;

        let t_spawn = Instant::now();
        let child = Command::new(&exe)
            .args([
                "null-worker",
                "--control-plane",
                &cp_addr.to_string(),
                "--listen",
                "127.0.0.1:0",
                "--capacity",
                "64",
                "--identity",
                "join-bench-null-worker",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn null-worker `{}`: {e}", exe.display()))?;
        let mut child_guard = ChildGuard::new(child);

        let deadline = Instant::now() + Duration::from_secs(10);
        let timings_res = loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(res) => break res,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = child_guard.inner_mut().try_wait() {
                        child_guard.mark_reaped();
                        break Err(format!(
                            "null-worker exited early with {status} before completing join"
                        ));
                    }
                    if Instant::now() >= deadline {
                        break Err(
                            "timed out waiting for null-worker join and first spawn admit"
                                .to_owned(),
                        );
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err("mock control-plane thread terminated unexpectedly".to_owned());
                }
            }
        };

        child_guard.kill_and_wait();
        drop(_server_guard);

        let timings = timings_res?;
        let start_and_probe = timings.join_received.saturating_duration_since(t_spawn);
        let join_rtt = timings
            .join_replied
            .saturating_duration_since(timings.join_received);
        let first_accept = timings
            .admit_received
            .saturating_duration_since(timings.join_replied);
        let total_accept = timings.admit_received.saturating_duration_since(t_spawn);
        let host_cpus = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        Ok(Self {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            target: JoinTarget::Local,
            host_os: std::env::consts::OS,
            host_arch: std::env::consts::ARCH,
            host_cpus,
            download: PhaseStatus::Skipped("local binary"),
            shell_to_first_accept: PhaseStatus::Measured(total_accept),
            shell_to_first_interactive: PhaseStatus::Pending(
                "null-worker mode (requires rvisor-warden cold-boot ready path (R8))",
            ),
            phases: vec![
                JoinPhase {
                    id: "bundle_transfer",
                    description: "Download or stream single static worker bundle",
                    status: PhaseStatus::Skipped("local binary"),
                },
                JoinPhase {
                    id: "start_and_host_probe",
                    description: "Start null-worker process, probe host, and deliver JoinRequest",
                    status: PhaseStatus::Measured(start_and_probe),
                },
                JoinPhase {
                    id: "join_rpc_round_trip",
                    description: "Single-round-trip join RPC (JoinRequest -> JoinResponse)",
                    status: PhaseStatus::Measured(join_rtt),
                },
                JoinPhase {
                    id: "membership_commit",
                    description: "Commit worker record in membership/control plane",
                    status: PhaseStatus::Skipped("in-process mock control plane"),
                },
                JoinPhase {
                    id: "scheduler_push",
                    description: "Push joined worker immediately to scheduler worker table",
                    status: PhaseStatus::Skipped("in-process mock control plane"),
                },
                JoinPhase {
                    id: "first_spawn_accept",
                    description: "Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted",
                    status: PhaseStatus::Measured(first_accept),
                },
                JoinPhase {
                    id: "first_job_interactive",
                    description: "Emit SpawnReadyEvent::Ready (warden control socket accepting exec)",
                    status: PhaseStatus::Pending("null-worker mode (requires rvisor-warden R8)"),
                },
            ],
        })
    }
}

struct LiveJoinTimings {
    join_received: Instant,
    join_replied: Instant,
    admit_received: Instant,
}

fn read_worker_frame<R: Read>(reader: &mut R) -> Result<(FrameHeader, WorkerMessage), String> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    reader
        .read_exact(&mut hdr_buf)
        .map_err(|e| format!("read frame header failed: {e}"))?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| format!("decode frame header: {e}"))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        reader
            .read_exact(&mut payload)
            .map_err(|e| format!("read frame payload failed: {e}"))?;
        full.extend_from_slice(&payload);
    }
    WorkerMessage::decode_frame(&full).map_err(|e| format!("decode worker frame: {e}"))
}

fn run_mock_join_cp(listener: TcpListener, stop: &AtomicBool) -> Result<LiveJoinTimings, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking on mock listener failed: {e}"))?;
    let accept_deadline = Instant::now() + Duration::from_secs(10);
    let mut accept_polls = 0u32;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if stop.load(Ordering::Acquire) {
                    return Err("mock control-plane cancelled before accept".to_owned());
                }
                if Instant::now() >= accept_deadline {
                    return Err("timed out waiting for null-worker TCP connection".to_owned());
                }
                accept_polls = accept_polls.saturating_add(1);
                if accept_polls <= 20 {
                    thread::yield_now();
                } else if accept_polls <= 60 {
                    thread::sleep(Duration::from_micros(50));
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Err(e) => return Err(format!("accept null-worker failed: {e}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("set_nonblocking(false) on accepted stream failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let (hdr, msg) = read_worker_frame(&mut stream)?;
    let join_received = Instant::now();
    let negotiated = match msg {
        WorkerMessage::JoinRequest(req) => {
            negotiate_protocol_version(req.min_protocol_version, req.max_protocol_version)
                .ok_or_else(|| "no compatible protocol version in JoinRequest".to_owned())?
        }
        other => return Err(format!("expected JoinRequest, got {other:?}")),
    };

    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: negotiated,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 60_000,
        fence_margin_ms: 10_000,
        tunnel_key: [0x55; 32],
        telemetry_interval_ms: 5_000,
    });
    let resp_frame = join_resp
        .encode_frame_with_version(negotiated, hdr.correlation_id)
        .map_err(|e| format!("encode JoinResponse: {e}"))?;
    stream
        .write_all(&resp_frame)
        .map_err(|e| format!("write JoinResponse: {e}"))?;
    let join_replied = Instant::now();

    let spec_blob = BlobId {
        tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest: [0x88; 32],
    };
    let spawn = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0x77; 16],
            job_id: JobId::new(0, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot { spec: spec_blob },
            mode: SpawnMode::Resume,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 250,
                memory_mib: 128,
            },
            deadline_unix_ms: 0,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        }],
    });
    let spawn_frame = spawn
        .encode_frame_with_version(negotiated, 2)
        .map_err(|e| format!("encode SpawnBatch: {e}"))?;
    stream
        .write_all(&spawn_frame)
        .map_err(|e| format!("write SpawnBatch: {e}"))?;

    loop {
        let (_, reply) = read_worker_frame(&mut stream)?;
        if let WorkerMessage::SpawnAdmitReply(admit) = reply {
            if !matches!(admit.decision, AdmitDecision::Admitted) {
                return Err(format!("first spawn was not admitted: {admit:?}"));
            }
            return Ok(LiveJoinTimings {
                join_received,
                join_replied,
                admit_received: Instant::now(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_scoreboard_reports_all_required_phases() {
        let report = JoinReport::unimplemented_skeleton(JoinTarget::Local);
        let ids: Vec<&str> = report.phases.iter().map(|p| p.id).collect();
        assert_eq!(
            ids,
            vec![
                "bundle_transfer",
                "start_and_host_probe",
                "join_rpc_round_trip",
                "membership_commit",
                "scheduler_push",
                "first_spawn_accept",
                "first_job_interactive",
            ]
        );
        let table = report.format_table();
        assert!(table.contains("shell_to_first_accept"));
        assert!(table.contains("join_rpc_round_trip"));
        let json = report.format_json();
        assert!(json.contains("\"scoreboard\":\"join\""));
        assert!(json.contains("\"first_job_interactive\""));
    }
}
