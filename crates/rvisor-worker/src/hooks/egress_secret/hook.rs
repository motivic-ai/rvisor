//! Per-worker zero-trust MITM egress secret-injection proxy lifecycle hook.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};
use rvisor_worker_switch::egress_proxy::{
    AdminRuleSpec, EgressProxyAdminClient, EgressProxyServer, PROXY_AUTH_USERNAME,
};

use crate::hooks::{JobLifecycleHook, JobSpawnContext};

use super::ca_stage::{CaStageDir, remove_sandbox_ca};
use super::env::{
    DEFAULT_GUEST_CA_BUNDLE_PATH, EgressSecretBinding, EgressSecretHookError,
    build_guest_proxy_env, prepare_sandbox_secrets,
};

/// Backend backing [`EgressSecretProxyHook`]: either an embedded in-process
/// [`EgressProxyServer`] (for unit tests) or a switch-hosted proxy controlled over
/// [`EgressProxyAdminClient`] (Option B production path).
pub enum EgressProxyBackend {
    /// Embedded in-process MITM egress proxy server.
    InProcess(Arc<EgressProxyServer>),
    /// Switch-hosted MITM egress proxy managed over the worker-local Unix-socket admin RPC.
    SwitchAdmin {
        client: EgressProxyAdminClient,
        gateway_addr: SocketAddr,
    },
}

impl fmt::Debug for EgressProxyBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InProcess(proxy) => f
                .debug_tuple("InProcess")
                .field(&proxy.local_addr())
                .finish(),
            Self::SwitchAdmin {
                client,
                gateway_addr,
            } => f
                .debug_struct("SwitchAdmin")
                .field("client", client)
                .field("gateway_addr", gateway_addr)
                .finish(),
        }
    }
}

/// Result of preparing egress secret injection and guest environment staging
/// for a single sandbox placement.
///
/// [`fmt::Debug`] redacts all `guest_env` values so neither proxy tokens nor
/// direct-env secrets can leak into logs.
pub struct PreparedSandboxEgress {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub attempt: u32,
    pub epoch: PlacementEpoch,
    /// Host path to the staged per-sandbox ephemeral CA PEM file, present whenever
    /// at least one proxy-injected secret was configured.
    pub ca_pem_host_path: Option<PathBuf>,
    /// Target path inside the guest filesystem where the CA PEM is mounted/staged.
    pub guest_ca_path: String,
    /// Guest environment variables ready to merge into cold-boot/spawn env.
    /// Contains ONLY opaque placeholders for proxy-injected secrets, never raw values.
    pub guest_env: Vec<(String, String)>,
    /// Whether this sandbox was registered with the per-worker egress proxy.
    pub proxy_registered: bool,
}

impl fmt::Debug for PreparedSandboxEgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env_keys: Vec<&str> = self.guest_env.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("PreparedSandboxEgress")
            .field("job_id", &self.job_id)
            .field("tenant_id", &self.tenant_id)
            .field("attempt", &self.attempt)
            .field("epoch", &self.epoch)
            .field("ca_pem_host_path", &self.ca_pem_host_path)
            .field("guest_ca_path", &self.guest_ca_path)
            .field("guest_env_keys", &env_keys)
            .field("guest_env_values", &"<redacted>")
            .field("proxy_registered", &self.proxy_registered)
            .finish()
    }
}

struct TrackedSandbox {
    attempt: u32,
    epoch: PlacementEpoch,
    ca_path: Option<PathBuf>,
    proxy_registered: bool,
}

/// Per-worker [`JobLifecycleHook`] that manages zero-trust MITM egress proxy
/// registration, per-sandbox ephemeral CA PEM staging, and `(attempt, epoch)`-fenced
/// teardown on exit commit.
pub struct EgressSecretProxyHook {
    backend: EgressProxyBackend,
    ca_stage: CaStageDir,
    guest_ca_path: String,
    proxy_listen_override: Option<SocketAddr>,
    no_proxy: Option<String>,
    tracked: Mutex<HashMap<JobId, TrackedSandbox>>,
}

impl fmt::Debug for EgressSecretProxyHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressSecretProxyHook")
            .field("backend", &self.backend)
            .field("proxy_addr", &self.proxy_addr())
            .field("ca_stage_root", &self.ca_stage.root())
            .field("guest_ca_path", &self.guest_ca_path)
            .field("proxy_listen_override", &self.proxy_listen_override)
            .field("tracked_count", &self.tracked_count())
            .finish()
    }
}

impl EgressSecretProxyHook {
    /// Construct a new hook backed by an in-process [`EgressProxyServer`], staging
    /// ephemeral CA PEM files under `ca_stage_root`.
    pub fn new(proxy: Arc<EgressProxyServer>, ca_stage_root: impl Into<PathBuf>) -> Self {
        Self::with_backend(EgressProxyBackend::InProcess(proxy), ca_stage_root)
    }

    /// Construct a new Option B hook backed by a switch-hosted egress proxy accessed
    /// over `client`, advertising `gateway_addr` inside guest proxy URLs and staging
    /// ephemeral CA PEM files under `ca_stage_root`.
    pub fn with_switch_admin(
        client: EgressProxyAdminClient,
        gateway_addr: SocketAddr,
        ca_stage_root: impl Into<PathBuf>,
    ) -> Self {
        Self::with_backend(
            EgressProxyBackend::SwitchAdmin {
                client,
                gateway_addr,
            },
            ca_stage_root,
        )
    }

    /// Construct a new hook backed by an explicit [`EgressProxyBackend`].
    pub fn with_backend(backend: EgressProxyBackend, ca_stage_root: impl Into<PathBuf>) -> Self {
        Self {
            backend,
            ca_stage: CaStageDir::new(ca_stage_root),
            guest_ca_path: DEFAULT_GUEST_CA_BUNDLE_PATH.to_owned(),
            proxy_listen_override: None,
            no_proxy: None,
            tracked: Mutex::new(HashMap::new()),
        }
    }

    /// Override the proxy address advertised inside guest `HTTP_PROXY`/`HTTPS_PROXY`
    /// environment variables (for example, the worker gateway IP visible inside
    /// a guest network namespace).
    pub fn with_guest_proxy_addr(mut self, addr: SocketAddr) -> Self {
        self.proxy_listen_override = Some(addr);
        self
    }

    /// Override the guest CA bundle path advertised in `SSL_CERT_FILE`,
    /// `REQUESTS_CA_BUNDLE`, and `NODE_EXTRA_CA_CERTS`.
    pub fn with_guest_ca_path(mut self, path: impl Into<String>) -> Self {
        self.guest_ca_path = path.into();
        self
    }

    /// Override the `NO_PROXY` / `no_proxy` bypass list injected into guest env.
    pub fn with_no_proxy(mut self, no_proxy: impl Into<String>) -> Self {
        self.no_proxy = Some(no_proxy.into());
        self
    }

    /// Return the root directory used to stage per-sandbox ephemeral CA PEM files.
    pub fn ca_stage_root(&self) -> &Path {
        self.ca_stage.root()
    }

    /// Return the proxy socket address advertised to guests.
    pub fn proxy_addr(&self) -> SocketAddr {
        self.proxy_listen_override
            .unwrap_or_else(|| match &self.backend {
                EgressProxyBackend::InProcess(proxy) => proxy.local_addr(),
                EgressProxyBackend::SwitchAdmin { gateway_addr, .. } => *gateway_addr,
            })
    }

    /// Return the number of currently tracked live sandbox proxy registrations.
    pub fn tracked_count(&self) -> usize {
        self.tracked.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn unregister_backend(&self, job_id: JobId) {
        match &self.backend {
            EgressProxyBackend::InProcess(proxy) => {
                proxy.unregister_sandbox(job_id);
            }
            EgressProxyBackend::SwitchAdmin { client, .. } => {
                let _ = client.unregister_sandbox(job_id);
            }
        }
    }

    /// Validate `bindings` and prepare egress secret injection for `(job_id, attempt, epoch)`.
    ///
    /// Option B zero-tax invariant:
    /// - When `bindings` is empty or contains ONLY [`super::EgressSecretMode::DirectEnv`]
    ///   entries: issues **ZERO** proxy/admin RPCs and **ZERO** CA staging, returning only
    ///   the direct environment pairs.
    /// - When one or more [`super::EgressSecretMode::ProxyInjected`] bindings are present:
    ///   registers rules with the configured backend (`InProcess` or `SwitchAdmin`),
    ///   atomically stages the sandbox's ephemeral CA PEM (`0o600`), and returns guest env
    ///   containing proxy URLs, CA paths, placeholders (`rvsec_ph_...`), and any direct-env
    ///   bindings.
    /// - If CA staging or env construction fails after proxy registration, rolls back
    ///   the proxy registration and any partial CA file so nothing leaks.
    pub fn prepare_sandbox(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        attempt: u32,
        epoch: PlacementEpoch,
        bindings: &[EgressSecretBinding],
    ) -> Result<PreparedSandboxEgress, EgressSecretHookError> {
        let prepared = prepare_sandbox_secrets(bindings)?;

        if prepared.proxy_rules.is_empty() {
            // Option B zero-tax path: never invoke admin RPCs or create CA directories
            // unless an older placement of this exact `job_id` previously had proxy state.
            let prev_ca = {
                let mut map = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&job_id).and_then(|prev| {
                    if prev.proxy_registered {
                        self.unregister_backend(job_id);
                    }
                    prev.ca_path
                })
            };
            if let Some(ca) = prev_ca {
                remove_sandbox_ca(&ca);
            }

            return Ok(PreparedSandboxEgress {
                job_id,
                tenant_id,
                attempt,
                epoch,
                ca_pem_host_path: None,
                guest_ca_path: self.guest_ca_path.clone(),
                guest_env: prepared.secret_env_vars,
                proxy_registered: false,
            });
        }

        // Hold `self.tracked` across registration, rollback, and map update so
        // the backend (keyed only by `JobId`) and `(attempt, epoch)` fencing stay
        // strictly atomic against concurrent `teardown_sandbox` or rollback calls.
        let (ca_path, guest_env, prev_ca) = {
            let mut map = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            let (ca_cert_pem, proxy_url) = match &self.backend {
                EgressProxyBackend::InProcess(proxy) => {
                    let handle = proxy.register_sandbox(job_id, tenant_id, prepared.proxy_rules)?;
                    let url = handle.proxy_url(self.proxy_addr());
                    (handle.ca_cert_pem().to_owned(), url)
                }
                EgressProxyBackend::SwitchAdmin { client, .. } => {
                    // `POST /sandboxes` uses exclusive registration (409 on existing `job_id`);
                    // unregister any superseded placement for this `job_id` first.
                    if map.get(&job_id).is_some_and(|prev| prev.proxy_registered) {
                        let _ = client.unregister_sandbox(job_id);
                    }
                    let admin_rules: Vec<AdminRuleSpec> = prepared
                        .proxy_rules
                        .iter()
                        .map(|r| AdminRuleSpec {
                            name: r.name.clone(),
                            env_name: r.env_name.clone(),
                            placeholder: Some(r.placeholder.clone()),
                            value: r.value.clone(),
                            allow_hosts: r
                                .allow_hosts
                                .iter()
                                .map(|h| h.as_str().to_owned())
                                .collect(),
                            scope: Some(r.scope),
                        })
                        .collect();
                    let registered = client.register_sandbox(
                        job_id,
                        tenant_id,
                        Some(&self.guest_ca_path),
                        &admin_rules,
                    )?;
                    let url = format!(
                        "http://{PROXY_AUTH_USERNAME}:{}@{}",
                        registered.proxy_token,
                        self.proxy_addr()
                    );
                    (registered.ca_cert_pem, url)
                }
            };

            let ca_path = match self.ca_stage.stage(job_id, attempt, epoch, &ca_cert_pem) {
                Ok(path) => path,
                Err(err) => {
                    self.unregister_backend(job_id);
                    if let Some(prev) = map.remove(&job_id)
                        && let Some(old_ca) = prev.ca_path
                    {
                        remove_sandbox_ca(&old_ca);
                    }
                    return Err(EgressSecretHookError::CaStage(err));
                }
            };

            let guest_env = match build_guest_proxy_env(
                &proxy_url,
                &self.guest_ca_path,
                self.no_proxy.as_deref(),
                &prepared.secret_env_vars,
            ) {
                Ok(env) => env,
                Err(err) => {
                    self.unregister_backend(job_id);
                    remove_sandbox_ca(&ca_path);
                    if let Some(prev) = map.remove(&job_id)
                        && let Some(old_ca) = prev.ca_path
                    {
                        remove_sandbox_ca(&old_ca);
                    }
                    return Err(err);
                }
            };

            let prev_ca = map
                .insert(
                    job_id,
                    TrackedSandbox {
                        attempt,
                        epoch,
                        ca_path: Some(ca_path.clone()),
                        proxy_registered: true,
                    },
                )
                .and_then(|prev| prev.ca_path)
                .filter(|old| old != &ca_path);

            (ca_path, guest_env, prev_ca)
        };

        if let Some(old_ca) = prev_ca {
            remove_sandbox_ca(&old_ca);
        }

        Ok(PreparedSandboxEgress {
            job_id,
            tenant_id,
            attempt,
            epoch,
            ca_pem_host_path: Some(ca_path),
            guest_ca_path: self.guest_ca_path.clone(),
            guest_env,
            proxy_registered: true,
        })
    }

    /// Tear down egress proxy registration and staged CA PEM for `(job_id, attempt, epoch)`.
    ///
    /// Fenced by `(attempt, epoch)`: delayed or duplicate teardowns for older placements
    /// never unregister or delete the CA file of a newer live placement of the same `job_id`.
    pub fn teardown_sandbox(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        let removed_ca = {
            let mut map = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            let matches = map
                .get(&job_id)
                .is_some_and(|entry| entry.attempt == attempt && entry.epoch == epoch);
            if matches {
                map.remove(&job_id).and_then(|entry| {
                    if entry.proxy_registered {
                        self.unregister_backend(job_id);
                    }
                    entry.ca_path
                })
            } else {
                None
            }
        };

        if let Some(ca_path) = removed_ca {
            remove_sandbox_ca(&ca_path);
        }
    }
}

impl JobLifecycleHook for EgressSecretProxyHook {
    fn after_spawn(&self, _ctx: &JobSpawnContext) -> io::Result<()> {
        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        self.teardown_sandbox(job_id, attempt, epoch);
    }
}

impl Drop for EgressSecretProxyHook {
    fn drop(&mut self) {
        let tracked = std::mem::take(self.tracked.get_mut().unwrap_or_else(|e| e.into_inner()));
        for (job_id, entry) in tracked {
            if entry.proxy_registered {
                self.unregister_backend(job_id);
            }
            if let Some(ca_path) = entry.ca_path {
                remove_sandbox_ca(&ca_path);
            }
        }
    }
}
