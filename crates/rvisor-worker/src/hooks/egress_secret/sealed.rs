//! Option B sealed `SpawnItem::sealed_secrets` unsealing, validation, and preparation.

use std::fmt;

use rvisor_infra_svid::{
    SEALED_SCOPE_BODY, SEALED_SCOPE_HEADERS, SEALED_SCOPE_KNOWN_MASK, SEALED_SECRETS_KEY_LEN,
    SealedSecretsError, SpawnSecretsAad, SpawnSecretsBundle, unseal_spawn_secrets,
};
use rvisor_protocol::{RefusalReason, SpawnItem};
use rvisor_worker_switch::egress_proxy::{
    AllowHostPattern, DEFAULT_MAX_BODY_BYTES, SecretInjectionScope,
};

use super::env::{
    DEFAULT_GUEST_CA_BUNDLE_PATH, EgressSecretBinding, EgressSecretHookError,
    prepare_sandbox_secrets,
};
use super::hook::{EgressSecretProxyHook, PreparedSandboxEgress};

/// Errors returned when validating or preparing [`SpawnItem::sealed_secrets`].
///
/// Display and Debug representations never include secret values, key material, or ciphertext.
#[derive(Debug)]
pub enum SealedSpawnSecretsError {
    /// `SpawnItem::sealed_secrets` was non-empty, but no `--secrets-seal-key-file` is configured.
    MissingSealKey,
    /// AEAD unsealing failed (tampered ciphertext, wrong key, wrong version, or AAD mismatch).
    Unseal(SealedSecretsError),
    /// The unsealed bundle carries `egress_secrets`, but no switch egress proxy admin backend
    /// is configured on this worker.
    MissingEgressProxyBackend,
    /// An `egress_secrets` entry carried an invalid `allow_hosts` pattern or unknown scope bits.
    InvalidRule(String),
    /// Proxy registration, CA staging, or guest environment construction failed.
    Hook(EgressSecretHookError),
}

impl SealedSpawnSecretsError {
    /// Map any sealed-secrets failure to the worker admission refusal reason (always fail-closed).
    pub const fn refusal_reason(&self) -> RefusalReason {
        RefusalReason::InvalidSpec
    }
}

impl fmt::Display for SealedSpawnSecretsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSealKey => {
                f.write_str("spawn item carries sealed_secrets, but worker has no secrets seal key")
            }
            Self::Unseal(err) => write!(f, "failed to unseal spawn secrets: {err}"),
            Self::MissingEgressProxyBackend => f.write_str(
                "spawn item carries egress_secrets, but worker has no egress proxy admin backend",
            ),
            Self::InvalidRule(msg) => write!(f, "invalid sealed egress secret rule: {msg}"),
            Self::Hook(err) => write!(f, "failed to prepare sealed spawn secrets: {err}"),
        }
    }
}

impl std::error::Error for SealedSpawnSecretsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unseal(err) => Some(err),
            Self::Hook(err) => Some(err),
            _ => None,
        }
    }
}

impl From<EgressSecretHookError> for SealedSpawnSecretsError {
    fn from(err: EgressSecretHookError) -> Self {
        Self::Hook(err)
    }
}

/// Decode a `SealedEgressSecret::scope` bitmask into a [`SecretInjectionScope`].
pub fn decode_injection_scope(scope: u8) -> Result<SecretInjectionScope, SealedSpawnSecretsError> {
    if (scope & !SEALED_SCOPE_KNOWN_MASK) != 0 {
        return Err(SealedSpawnSecretsError::InvalidRule(format!(
            "unknown injection scope bits: {scope:#x}"
        )));
    }
    Ok(SecretInjectionScope {
        headers: (scope & SEALED_SCOPE_HEADERS) != 0,
        body: (scope & SEALED_SCOPE_BODY) != 0,
        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
    })
}

/// Convert an unsealed [`SpawnSecretsBundle`] into validated [`EgressSecretBinding`] entries.
pub fn bundle_to_bindings(
    bundle: &SpawnSecretsBundle,
) -> Result<Vec<EgressSecretBinding>, SealedSpawnSecretsError> {
    let mut bindings = Vec::with_capacity(bundle.env_secrets.len() + bundle.egress_secrets.len());
    for (name, value) in &bundle.env_secrets {
        bindings.push(EgressSecretBinding::direct_env(name.clone(), value.clone()));
    }
    for secret in &bundle.egress_secrets {
        let mut allow_hosts = Vec::with_capacity(secret.allow_hosts.len());
        for raw_host in &secret.allow_hosts {
            let pat = AllowHostPattern::parse(raw_host).map_err(|e| {
                SealedSpawnSecretsError::InvalidRule(format!("secret {:?}: {e}", secret.env_name))
            })?;
            allow_hosts.push(pat);
        }
        let scope = decode_injection_scope(secret.scope)?;
        bindings.push(EgressSecretBinding::proxy_injected(
            secret.env_name.clone(),
            secret.value.clone(),
            allow_hosts,
            scope,
        ));
    }
    Ok(bindings)
}

/// Validate `item.sealed_secrets` at admission time without issuing any proxy RPCs or disk I/O.
///
/// Fails closed (yielding [`RefusalReason::InvalidSpec`] via
/// [`SealedSpawnSecretsError::refusal_reason`]) when:
/// - `item.sealed_secrets` is non-empty and `seal_key` is `None`;
/// - AEAD authentication fails (tampered ciphertext, wrong key, or mismatched
///   `(job_id, tenant_id, attempt, epoch)` AAD);
/// - env names or host patterns are invalid; or
/// - `egress_secrets` is non-empty while `has_egress_proxy_backend` is `false`.
pub fn validate_sealed_spawn_secrets(
    item: &SpawnItem,
    seal_key: Option<&[u8; SEALED_SECRETS_KEY_LEN]>,
    has_egress_proxy_backend: bool,
) -> Result<(), SealedSpawnSecretsError> {
    if item.sealed_secrets.is_empty() {
        return Ok(());
    }
    let key = seal_key.ok_or(SealedSpawnSecretsError::MissingSealKey)?;
    let aad = SpawnSecretsAad {
        job_id: item.job_id,
        tenant_id: item.tenant_id,
        attempt: item.attempt,
        epoch: item.epoch,
    };
    let bundle = unseal_spawn_secrets(key, &aad, &item.sealed_secrets)
        .map_err(SealedSpawnSecretsError::Unseal)?;
    if bundle.has_egress_secrets() && !has_egress_proxy_backend {
        return Err(SealedSpawnSecretsError::MissingEgressProxyBackend);
    }
    let bindings = bundle_to_bindings(&bundle)?;
    let _ = prepare_sandbox_secrets(&bindings)?;
    Ok(())
}

/// Unseal `item.sealed_secrets` with `(job_id, tenant_id, attempt, epoch)` AAD and
/// prepare Option B guest environment + optional switch MITM egress proxy registration.
///
/// Option B zero-tax guarantees:
/// - Empty `item.sealed_secrets` -> returns `Ok(None)` immediately (no key required, zero RPCs,
///   zero CA staging).
/// - `env_secrets`-only bundle -> unseals & returns direct env pairs with `proxy_registered = false`
///   and `ca_pem_host_path = None` (zero admin RPCs, zero CA staging, works without a proxy backend).
/// - `egress_secrets` present -> requires `hook: Some(...)`, registers rules over the configured
///   backend, stages ephemeral CA PEM (`0o600`), and returns guest env with placeholders +
///   `HTTP_PROXY`/`HTTPS_PROXY` + CA env vars + any direct env vars.
pub fn prepare_sealed_spawn_secrets(
    item: &SpawnItem,
    seal_key: Option<&[u8; SEALED_SECRETS_KEY_LEN]>,
    hook: Option<&EgressSecretProxyHook>,
) -> Result<Option<PreparedSandboxEgress>, SealedSpawnSecretsError> {
    if item.sealed_secrets.is_empty() {
        return Ok(None);
    }
    let key = seal_key.ok_or(SealedSpawnSecretsError::MissingSealKey)?;
    let aad = SpawnSecretsAad {
        job_id: item.job_id,
        tenant_id: item.tenant_id,
        attempt: item.attempt,
        epoch: item.epoch,
    };
    let bundle = unseal_spawn_secrets(key, &aad, &item.sealed_secrets)
        .map_err(SealedSpawnSecretsError::Unseal)?;
    let bindings = bundle_to_bindings(&bundle)?;

    if !bundle.has_egress_secrets() {
        if let Some(hook) = hook {
            return hook
                .prepare_sandbox(
                    item.job_id,
                    item.tenant_id,
                    item.attempt.0,
                    item.epoch,
                    &bindings,
                )
                .map(Some)
                .map_err(SealedSpawnSecretsError::Hook);
        }
        let prepared = prepare_sandbox_secrets(&bindings)?;
        return Ok(Some(PreparedSandboxEgress {
            job_id: item.job_id,
            tenant_id: item.tenant_id,
            attempt: item.attempt.0,
            epoch: item.epoch,
            ca_pem_host_path: None,
            guest_ca_path: DEFAULT_GUEST_CA_BUNDLE_PATH.to_owned(),
            guest_env: prepared.secret_env_vars,
            proxy_registered: false,
        }));
    }

    let hook = hook.ok_or(SealedSpawnSecretsError::MissingEgressProxyBackend)?;
    hook.prepare_sandbox(
        item.job_id,
        item.tenant_id,
        item.attempt.0,
        item.epoch,
        &bindings,
    )
    .map(Some)
    .map_err(SealedSpawnSecretsError::Hook)
}
