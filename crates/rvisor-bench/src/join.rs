//! Join scoreboard reporting the three headline metrics and per-phase breakdown
//! for bringing a fresh worker from shell access to first accepted job and first
//! interactive sandbox.

use std::time::Duration;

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
                    id: "first_sandbox_interactive",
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
            "target: {} | host: {}/{} ({} CPUs)\n",
            self.target.label(),
            self.host_os,
            self.host_arch,
            self.host_cpus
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
            "{{\"scoreboard\":\"join\",\"target\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"target_shell_to_first_accept_ms\":{},\"metrics\":{{\"download\":{},\"shell_to_first_accept\":{},\"shell_to_first_interactive\":{}}},\"phases\":[{}]}}",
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
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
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
                "first_sandbox_interactive",
            ]
        );
        let table = report.format_table();
        assert!(table.contains("shell_to_first_accept"));
        assert!(table.contains("join_rpc_round_trip"));
        let json = report.format_json();
        assert!(json.contains("\"scoreboard\":\"join\""));
        assert!(json.contains("\"first_sandbox_interactive\""));
    }
}
