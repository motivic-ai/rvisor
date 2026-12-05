use std::collections::BTreeMap;
use std::time::Instant;

use crate::router_tokens::RouterTokenStore;
use crate::service_auth::ServiceTokenStore;
use crate::tenancy::fill_random_bytes;
use crate::tunnels::format_tunnel_id;

const TUNNEL_LABEL_LEN: usize = 20;
const BASE32_LOWER: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const MAX_TUNNEL_LABEL_ATTEMPTS: usize = 8;

use rvisor_protocol::{JobId, ProjectId};

use crate::service_auth::ServiceAuthMode;

use super::aliases::MAX_TUNNELS_PER_JOB;
use super::hostname::{is_reserved_control_domain, now_unix_ms};
use super::ingress_model::{
    BalancingPolicy, DomainKind, ExposureMode, IngressRouteRecord, IngressTarget,
    JobTunnelCreateOutcome, JobTunnelError, JobTunnelRecord, JobTunnelRotateError, ReplicaAddress,
    ReplicaEndpoint, ReplicaState, StoredJobTunnel, index_route, remove_route_locked,
};
use super::ingress_store::IngressDirectory;

impl IngressDirectory {
    /// Get or create the tunnel route owned by `job_id` for `port`.
    ///
    /// Lock order: `IngressDirectory::inner` -> `ServiceTokenStore::inner` -> `VersionSignal`.
    /// Because the derived token hash is installed before the route is published under the
    /// same write lock, a concurrent caller seeing `Existing` is guaranteed the token record
    /// already exists, and a token-store failure leaves the directory untouched.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_job_tunnel(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        port: u16,
        auth_mode: ServiceAuthMode,
        has_placement: bool,
        token_key: &ring::hmac::Key,
        service_tokens: &ServiceTokenStore,
    ) -> Result<JobTunnelCreateOutcome, JobTunnelError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.job_tunnels.get(&job_id).and_then(|m| m.get(&port))
            && let Some(rec) = guard.routes.get(&entry.hostname)
            && let IngressTarget::ReplicaPool {
                service_id,
                auth_mode: existing_mode,
                ..
            } = &rec.target
        {
            if *existing_mode != auth_mode {
                return Err(JobTunnelError::AuthModeConflict {
                    tunnel_id: entry.tunnel_id,
                    auth_mode: *existing_mode,
                });
            }
            return Ok(JobTunnelCreateOutcome::Existing(JobTunnelRecord {
                tunnel_id: entry.tunnel_id,
                hostname: rec.hostname.clone(),
                service_id: service_id.clone(),
                tenant_id: rec.tenant_id,
                port,
                auth_mode: *existing_mode,
                generation: entry.generation,
                created_at_unix_ms: entry.created_at_unix_ms,
            }));
        }

        if guard.job_tunnels.get(&job_id).map_or(0, BTreeMap::len) >= MAX_TUNNELS_PER_JOB {
            return Err(JobTunnelError::TooManyTunnelsPerJob);
        }
        if guard.total_tunnels >= guard.max_tunnels_total {
            return Err(JobTunnelError::TooManyTunnelsTotal(guard.max_tunnels_total));
        }

        let now = Instant::now();
        let mut chosen: Option<(String, String)> = None;
        for _ in 0..MAX_TUNNEL_LABEL_ATTEMPTS {
            let mut raw = [0u8; TUNNEL_LABEL_LEN];
            fill_random_bytes(&mut raw).map_err(JobTunnelError::RngFailed)?;
            let mut label = String::with_capacity(TUNNEL_LABEL_LEN);
            for b in raw {
                label.push(BASE32_LOWER[(b & 0x1f) as usize] as char);
            }
            let host = format!("{label}.{}", guard.apps_domain);
            let service_id = format!("tunnel-{label}");
            if !guard.routes.contains_key(&host)
                && guard.released.holder(&host, now).is_none()
                && !guard.service_hosts.contains_key(&service_id)
                && !is_reserved_control_domain(&host, &guard.reserved_domains)
            {
                chosen = Some((host, service_id));
                break;
            }
        }
        let Some((host, service_id)) = chosen else {
            return Err(JobTunnelError::RngFailed(
                "failed to allocate unique tunnel hostname".to_owned(),
            ));
        };

        let mut tunnel_id = [0u8; 16];
        fill_random_bytes(&mut tunnel_id).map_err(JobTunnelError::RngFailed)?;
        let generation = 1u64;
        let created_at_unix_ms = now_unix_ms();

        if auth_mode == ServiceAuthMode::BearerToken {
            let (token_id, token) =
                crate::tunnels::derive_tunnel_token(token_key, &tunnel_id, generation);
            service_tokens
                .set_derived_service_token(tenant_id, &service_id, &token_id, &token, "tunnel")
                .map_err(JobTunnelError::ServiceAuth)?;
        }

        let replicas = if has_placement {
            vec![ReplicaEndpoint {
                job_id,
                address: ReplicaAddress::Port(port),
                state: ReplicaState::Ready,
                reported_load_score: 0,
            }]
        } else {
            Vec::new()
        };

        let ver = guard.directory_version.bump(&self.version_signal);
        let rec = IngressRouteRecord {
            hostname: host.clone(),
            tenant_id,
            domain_kind: DomainKind::PlatformWildcard,
            exposure_mode: ExposureMode::SharedProxy,
            target: IngressTarget::ReplicaPool {
                service_id: service_id.clone(),
                tenant_id,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: false,
                drain_timeout_ms: 10_000,
                hold_timeout_ms: None,
                max_held: None,
                replicas,
                auth_mode,
            },
            cert_id: None,
            owner_job_id: Some(job_id),
            version: ver,
            updated_at_unix_ms: created_at_unix_ms,
        };
        let inner = &mut *guard;
        inner.released.forget(&host);
        index_route(&mut inner.service_hosts, &rec, true);
        inner.routes.insert(host.clone(), rec);
        inner.job_tunnels.entry(job_id).or_default().insert(
            port,
            StoredJobTunnel {
                hostname: host.clone(),
                tunnel_id,
                generation,
                created_at_unix_ms,
            },
        );
        inner.total_tunnels += 1;

        Ok(JobTunnelCreateOutcome::Created(JobTunnelRecord {
            tunnel_id,
            hostname: host,
            service_id,
            tenant_id,
            port,
            auth_mode,
            generation,
            created_at_unix_ms,
        }))
    }

    /// Return the single tunnel currently owned by `job_id` for `port`, if any.
    pub(crate) fn get_job_tunnel(&self, job_id: JobId, port: u16) -> Option<JobTunnelRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.job_tunnels.get(&job_id)?.get(&port)?;
        let rec = guard.routes.get(&entry.hostname)?;
        let IngressTarget::ReplicaPool {
            service_id,
            auth_mode,
            ..
        } = &rec.target
        else {
            return None;
        };
        Some(JobTunnelRecord {
            tunnel_id: entry.tunnel_id,
            hostname: rec.hostname.clone(),
            service_id: service_id.clone(),
            tenant_id: rec.tenant_id,
            port,
            auth_mode: *auth_mode,
            generation: entry.generation,
            created_at_unix_ms: entry.created_at_unix_ms,
        })
    }

    /// Return all tunnels currently owned by `job_id`, ordered by ascending port.
    pub(crate) fn list_job_tunnels(&self, job_id: JobId) -> Vec<JobTunnelRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let Some(ports) = guard.job_tunnels.get(&job_id) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(ports.len());
        for (&port, entry) in ports {
            if let Some(rec) = guard.routes.get(&entry.hostname)
                && let IngressTarget::ReplicaPool {
                    service_id,
                    auth_mode,
                    ..
                } = &rec.target
            {
                out.push(JobTunnelRecord {
                    tunnel_id: entry.tunnel_id,
                    hostname: rec.hostname.clone(),
                    service_id: service_id.clone(),
                    tenant_id: rec.tenant_id,
                    port,
                    auth_mode: *auth_mode,
                    generation: entry.generation,
                    created_at_unix_ms: entry.created_at_unix_ms,
                });
            }
        }
        out
    }

    /// Delete one tunnel owned by `job_id` for `port` (optionally guarded by `expected_tunnel_id`),
    /// revoking its tokens atomically under `IngressDirectory::inner -> ServiceTokenStore::inner
    /// -> RouterTokenStore::inner`. Returns the deleted tunnel ID bytes iff a tunnel was removed.
    pub(crate) fn delete_job_tunnel(
        &self,
        job_id: JobId,
        port: u16,
        expected_tunnel_id: Option<&str>,
        service_tokens: &ServiceTokenStore,
        router_tokens: &RouterTokenStore,
    ) -> Option<[u8; 16]> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.job_tunnels.get(&job_id).and_then(|m| m.get(&port))?;
        if let Some(want) = expected_tunnel_id
            && format_tunnel_id(&entry.tunnel_id) != want
        {
            return None;
        }
        let (host, removed_tunnel_id) = {
            let ports = guard.job_tunnels.get_mut(&job_id)?;
            let removed_entry = ports.remove(&port)?;
            if ports.is_empty() {
                guard.job_tunnels.remove(&job_id);
            }
            guard.total_tunnels = guard.total_tunnels.saturating_sub(1);
            (removed_entry.hostname, removed_entry.tunnel_id)
        };
        if let Some(rec) = remove_route_locked(&mut guard, &host) {
            if let IngressTarget::ReplicaPool { service_id, .. } = &rec.target {
                service_tokens.revoke_service(rec.tenant_id, service_id);
                router_tokens.revoke_all_for_service(rec.tenant_id, service_id);
            }
            guard.directory_version.bump(&self.version_signal);
            return Some(removed_tunnel_id);
        }
        None
    }

    /// Rotate the derived token of `(job_id, port)`, optionally guarded by `expected_tunnel_id`
    /// and `from_generation`. When `from_generation` is `None`, rotates unconditionally from the
    /// current generation to `cur_gen + 1`.
    ///
    /// Lock order: `IngressDirectory::inner` -> `ServiceTokenStore::inner`.
    pub(crate) fn rotate_job_tunnel(
        &self,
        job_id: JobId,
        port: u16,
        expected_tunnel_id: Option<&str>,
        from_generation: Option<u64>,
        token_key: &ring::hmac::Key,
        service_tokens: &ServiceTokenStore,
    ) -> Result<JobTunnelRecord, JobTunnelRotateError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some((hostname, tunnel_id, cur_gen, created_at_unix_ms)) = guard
            .job_tunnels
            .get(&job_id)
            .and_then(|m| m.get(&port))
            .map(|e| {
                (
                    e.hostname.clone(),
                    e.tunnel_id,
                    e.generation,
                    e.created_at_unix_ms,
                )
            })
        else {
            return Err(JobTunnelRotateError::NotFound);
        };
        if let Some(want_id) = expected_tunnel_id
            && format_tunnel_id(&tunnel_id) != want_id
        {
            return Err(JobTunnelRotateError::NotFound);
        }
        let Some((service_id, tenant_id, auth_mode)) =
            guard.routes.get(&hostname).and_then(|rec| {
                if let IngressTarget::ReplicaPool {
                    service_id,
                    auth_mode,
                    ..
                } = &rec.target
                {
                    Some((service_id.clone(), rec.tenant_id, *auth_mode))
                } else {
                    None
                }
            })
        else {
            return Err(JobTunnelRotateError::NotFound);
        };

        if auth_mode != ServiceAuthMode::BearerToken {
            return Err(JobTunnelRotateError::NotTokenAuth);
        }

        let effective_from = match from_generation {
            Some(fg) => {
                if fg.checked_add(1) == Some(cur_gen) {
                    return Ok(JobTunnelRecord {
                        tunnel_id,
                        hostname,
                        service_id,
                        tenant_id,
                        port,
                        auth_mode,
                        generation: cur_gen,
                        created_at_unix_ms,
                    });
                }
                if cur_gen != fg {
                    return Err(JobTunnelRotateError::GenerationConflict {
                        tunnel_id,
                        current_generation: cur_gen,
                    });
                }
                fg
            }
            None => cur_gen,
        };
        let Some(next_gen) = effective_from.checked_add(1) else {
            return Err(JobTunnelRotateError::GenerationConflict {
                tunnel_id,
                current_generation: cur_gen,
            });
        };

        let (token_id, token) =
            crate::tunnels::derive_tunnel_token(token_key, &tunnel_id, next_gen);
        service_tokens
            .set_derived_service_token(tenant_id, &service_id, &token_id, &token, "tunnel")
            .map_err(JobTunnelRotateError::ServiceAuth)?;

        if let Some(entry) = guard
            .job_tunnels
            .get_mut(&job_id)
            .and_then(|m| m.get_mut(&port))
        {
            entry.generation = next_gen;
        }
        if let Some(rec) = guard.routes.get_mut(&hostname) {
            rec.updated_at_unix_ms = now_unix_ms();
        }

        Ok(JobTunnelRecord {
            tunnel_id,
            hostname,
            service_id,
            tenant_id,
            port,
            auth_mode,
            generation: next_gen,
            created_at_unix_ms,
        })
    }

    /// Snapshot the set of jobs that currently own at least one tunnel route.
    pub(crate) fn tunnel_owner_jobs(&self) -> Vec<JobId> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.job_tunnels.keys().copied().collect()
    }

    /// Returns `true` if `job_id` currently owns at least one tunnel route.
    pub(crate) fn has_job_tunnels(&self, job_id: JobId) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .job_tunnels
            .get(&job_id)
            .is_some_and(|ports| !ports.is_empty())
    }

    /// Reconcile the member list of every tunnel owned by `job_id`.
    ///
    /// `has_live_placement` is `true` when the job is live with a placement and `false`
    /// when the job is pending or stopped (`Moved`). Bumps `directory_version` once iff
    /// at least one route changed.
    pub(crate) fn sync_job_tunnel_members(&self, job_id: JobId, has_live_placement: bool) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(ports) = guard.job_tunnels.get(&job_id) else {
            return false;
        };
        let entries: Vec<(u16, String)> = ports
            .iter()
            .map(|(&p, e)| (p, e.hostname.clone()))
            .collect();

        let mut updates: Vec<(String, Vec<ReplicaEndpoint>)> = Vec::new();
        for (port, host) in entries {
            let Some(rec) = guard.routes.get(&host) else {
                continue;
            };
            let IngressTarget::ReplicaPool {
                replicas: cur_replicas,
                ..
            } = &rec.target
            else {
                continue;
            };
            let desired_replicas = if has_live_placement {
                vec![ReplicaEndpoint {
                    job_id,
                    address: ReplicaAddress::Port(port),
                    state: ReplicaState::Ready,
                    reported_load_score: 0,
                }]
            } else {
                Vec::new()
            };
            if *cur_replicas != desired_replicas {
                updates.push((host, desired_replicas));
            }
        }

        if updates.is_empty() {
            return false;
        }

        let ver = guard.directory_version.bump(&self.version_signal);
        let now = now_unix_ms();
        for (host, desired_replicas) in updates {
            if let Some(rec) = guard.routes.get_mut(&host) {
                if let IngressTarget::ReplicaPool { replicas, .. } = &mut rec.target {
                    *replicas = desired_replicas;
                }
                rec.version = ver;
                rec.updated_at_unix_ms = now;
            }
        }
        true
    }

    /// Delete every tunnel route owned by `job_id`, revoking their tokens atomically under
    /// `IngressDirectory::inner -> ServiceTokenStore::inner -> RouterTokenStore::inner`,
    /// releasing their labels, and bumping `directory_version` once iff at least one route
    /// was removed.
    pub(crate) fn delete_all_job_tunnels(
        &self,
        job_id: JobId,
        service_tokens: &ServiceTokenStore,
        router_tokens: &RouterTokenStore,
    ) -> usize {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(ports) = guard.job_tunnels.remove(&job_id) else {
            return 0;
        };
        guard.total_tunnels = guard.total_tunnels.saturating_sub(ports.len());
        let mut removed = 0usize;
        for (_port, entry) in ports {
            if let Some(rec) = remove_route_locked(&mut guard, &entry.hostname) {
                if let IngressTarget::ReplicaPool { service_id, .. } = &rec.target {
                    service_tokens.revoke_service(rec.tenant_id, service_id);
                    router_tokens.revoke_all_for_service(rec.tenant_id, service_id);
                }
                removed += 1;
            }
        }
        if removed > 0 {
            guard.directory_version.bump(&self.version_signal);
        }
        removed
    }
}
