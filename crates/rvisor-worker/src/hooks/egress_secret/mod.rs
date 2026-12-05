//! Per-worker zero-trust MITM egress secret-injection proxy lifecycle hook
//! and guest CA/environment staging.

mod ca_stage;
mod env;
mod hook;
mod sealed;

#[cfg(test)]
mod tests;

pub use ca_stage::{CaStageDir, remove_sandbox_ca, stage_sandbox_ca};
pub use env::{
    DEFAULT_GUEST_CA_BUNDLE_PATH, DEFAULT_NO_PROXY, EgressSecretBinding, EgressSecretHookError,
    EgressSecretMode, PreparedSandboxSecrets, build_guest_proxy_env, prepare_sandbox_secrets,
    validate_env_name,
};
pub use hook::{EgressProxyBackend, EgressSecretProxyHook, PreparedSandboxEgress};
pub use sealed::{
    SealedSpawnSecretsError, bundle_to_bindings, decode_injection_scope,
    prepare_sealed_spawn_secrets, validate_sealed_spawn_secrets,
};
