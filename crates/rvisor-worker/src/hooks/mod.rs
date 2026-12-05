#![forbid(unsafe_code)]

//! Cross-swath worker hooks: spec validation, TLS 1.3 remote signing,
//! GPU slot scrub & broker cleanup, snapshot commit notifications, and
//! composable per-job lifecycle hooks.

pub mod egress_secret;
mod gpu_cleanup;
mod gpu_scrub_adapter;
mod gpu_scrub_cmd;
mod lifecycle;
mod spec_validator;
mod tls_signer;

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux"))]
mod gpu_scrub_cmd_tests;
#[cfg(all(test, target_os = "linux"))]
mod gpu_scrub_tests;

pub use egress_secret::{
    CaStageDir, DEFAULT_GUEST_CA_BUNDLE_PATH, DEFAULT_NO_PROXY, EgressProxyBackend,
    EgressSecretBinding, EgressSecretHookError, EgressSecretMode, EgressSecretProxyHook,
    PreparedSandboxEgress, PreparedSandboxSecrets, SealedSpawnSecretsError, build_guest_proxy_env,
    bundle_to_bindings, decode_injection_scope, prepare_sandbox_secrets,
    prepare_sealed_spawn_secrets, remove_sandbox_ca, stage_sandbox_ca, validate_env_name,
    validate_sealed_spawn_secrets,
};
pub use gpu_cleanup::{
    DefaultGpuCleanupAdapter, GpuBrokerCleaner, GpuCleanupHook, GpuCleanupReason, GpuCleanupReport,
    GpuScrubAdapter, GpuSlotState,
};
pub use gpu_scrub_adapter::PersistedGpuScrubAdapter;
pub(crate) use gpu_scrub_adapter::ScrubThread;
pub(crate) use gpu_scrub_cmd::{
    CommandGpuScrubber, DefaultHostGpuHealthChecker, DefaultHostGpuScrubber,
};
pub(crate) use lifecycle::current_process_uid;
pub use lifecycle::{
    JobLifecycleHook, JobSpawnContext, SnapshotCommitEvent, SnapshotCommittedHook, WorkerHooks,
};
pub use spec_validator::{
    BlobSpecValidator, IMAGE_BUILD_SPEC_MAGIC, MAX_SPEC_ENVELOPE_REFS,
    ReadOnlyLocalDirSpecValidator, SpecValidatorHook, is_image_build_spec_envelope,
};
pub use tls_signer::{
    RedactedKeyMaterial, TLS13_SERVER_VERIFY_PREFIX, TLS13_VERIFY_PAYLOAD_LEN_SHA256,
    TLS13_VERIFY_PAYLOAD_LEN_SHA384, TlsKeyId, TlsSignError, TlsSignRateLimit, TlsSignatureScheme,
    TlsSignerBackend, TlsSignerHook, UnconfiguredTlsSignerBackend,
    validate_tls13_server_verify_payload,
};

#[cfg(all(test, target_os = "linux"))]
use rvisor_protocol::JobId;
#[cfg(all(test, target_os = "linux"))]
use rvisor_warden_gpu::nvidia::GpuUuid;
#[cfg(all(test, target_os = "linux"))]
use rvisor_warden_gpu::scrub::{GpuLeaseState, GpuScrubber, GpuSlotKey, ScrubError};
#[cfg(all(test, target_os = "linux"))]
use std::path::{Path, PathBuf};
#[cfg(all(test, target_os = "linux"))]
use std::process::Command;
#[cfg(all(test, target_os = "linux"))]
use std::sync::{Arc, Mutex};
#[cfg(all(test, target_os = "linux"))]
use std::time::{Duration, Instant};

#[cfg(all(test, target_os = "linux"))]
use gpu_scrub_adapter::ScrubWake;
#[cfg(all(test, target_os = "linux"))]
use gpu_scrub_cmd::LastOutputLine;
#[cfg(all(test, target_os = "linux"))]
use std::collections::HashSet;
#[cfg(all(test, target_os = "linux"))]
use std::io::{self, Read, Write};
#[cfg(all(test, target_os = "linux"))]
use std::os::unix::net::UnixStream;
#[cfg(all(test, target_os = "linux"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(test, target_os = "linux"))]
use std::sync::mpsc;
#[cfg(all(test, target_os = "linux"))]
use std::thread;
