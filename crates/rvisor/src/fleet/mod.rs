//! Imperative SSH onboarding and declarative multi-locale `fleet.toml` orchestration.

pub mod config;
pub mod enroll;
pub mod https;
pub mod plan;
pub mod ssh;

#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_MAX_UNAVAILABLE, FleetConfig, FleetMetadata, HostEntry, LocaleConfig, WorkerHostEntry,
    parse_max_unavailable,
};
pub use enroll::{
    AttestationSpec, DEFAULT_OUTPUT_DIR, EnrolledControlPlane, EnrolledWorkerBundle,
    IssuedJoinTokenInfo, MintJoinTokenSpec, WorkerArtifactWriteOptions, WorkerEnrollParams,
    WrittenWorkerArtifacts, build_enrolled_worker_config, enroll_worker, enroll_worker_with_ca,
    extract_trust_domain_from_spiffe, fetch_trust_bundle, fetch_trust_bundle_with_ca,
    mint_join_token, mint_join_token_with_ca, write_enrolled_worker_artifacts,
};
pub use https::{
    DEFAULT_HTTP_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES, ENV_CA_CERT, HttpClientOptions, HttpScheme,
    ParsedHttpUrl, build_tls_client_config, load_ca_cert_pem, send_http_request,
};
pub use plan::{
    FleetPlan, FleetStep, ObservedFleet, ObservedHost, ObservedLocale, compute_fleet_diff,
    draft_fleet_config, write_local_cli_config,
};
pub use ssh::{
    DEFAULT_SSH_CONNECT_TIMEOUT_SECS, ENV_SSH_BIN, PROBE_REMOTE_CMD, ProbedHost, SshExecOutput,
    SshExecRequest, SshRunner, SshTarget, build_control_plane_bootstrap_cmd,
    build_edge_converge_cmd, build_onboard_install_cmd, build_worker_join_cmd,
    build_worker_join_enroll_cmd, build_worker_upgrade_cmd, execute_ssh, parse_probe_output,
    shell_quote,
};
