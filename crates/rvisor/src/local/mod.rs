//! Local stack orchestrator for `rvisor local up` and `rvisor local smoke`.

mod config;
mod fixtures;
mod health;
mod process;
mod smoke;
mod spawn;
mod stack;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wiring_test;

pub use config::{
    DEV_DOCKER_IMAGE, EffectiveBackend, EgressUplinkMode, LocalMode, LocalUpOptions,
    MAX_LOCAL_WORKERS, MAX_VIVID_UPPER_MIB, MIN_VIVID_UPPER_MIB, WorkerKind, validate_ip_cidr,
    validate_net_egress_block,
};
pub use fixtures::{
    DEFAULT_GUEST, LocalGuest, LocalShellGuest, VividWorkerWiring, create_api_key_file_if_missing,
    seed_fixture_blobs, seed_ubuntu_shell_blob,
};
pub use process::{
    DockerCommandSpec, TempDirGuard, build_macos_docker_spec, format_env_file,
    format_pid_file_lines, install_termination_flag,
};
pub use smoke::{SmokeReport, run_local_smoke};
pub use stack::LocalStack;

#[cfg(test)]
use fixtures::resolve_vivid_wiring;
#[cfg(test)]
use health::{client_addr_for_bind, parse_addr_hint};
#[cfg(test)]
use process::{ChildGuard, DataUnixBridge, write_env_file};
#[cfg(test)]
use spawn::{
    WorkerDataSocket, WorkerPagerSockets, build_api_command, build_data_relay_command,
    build_edge_command, build_pager_command, build_scheduler_command, build_worker_command,
    issue_edge_token, parse_edge_token,
};
#[cfg(test)]
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
#[cfg(test)]
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::time::{Duration, Instant};
