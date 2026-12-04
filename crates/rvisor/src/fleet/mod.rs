//! Imperative SSH onboarding and declarative multi-locale `fleet.toml` orchestration.

pub mod config;
pub mod plan;
pub mod ssh;

#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_MAX_UNAVAILABLE, FleetConfig, FleetMetadata, HostEntry, LocaleConfig, WorkerHostEntry,
    parse_max_unavailable,
};
pub use plan::{
    FleetPlan, FleetStep, ObservedFleet, ObservedHost, ObservedLocale, compute_fleet_diff,
    draft_fleet_config, write_local_cli_config,
};
pub use ssh::{
    PROBE_REMOTE_CMD, ProbedHost, SshRunner, SshTarget, build_onboard_install_cmd,
    build_worker_join_cmd, parse_probe_output, shell_quote,
};
