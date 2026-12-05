use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use mio::unix::SourceFd;
use mio::{Interest, Token};
use rvisor_protocol::{JobId, WorkerId};

use crate::dns::TcpDnsTable;
use crate::egress_throttle::{EgressBandwidthBucket, EgressBandwidthHandle, EgressBandwidthLimit};
use crate::gso::GroTable;
use crate::location::{MESH_ID_BIT, MeshMemberships, MeshNames, MeshSet};
use crate::nic::NicPort;
use crate::policy::{
    ExportedSandboxState, SandboxPolicyEngine, StateTokenError, seal_sandbox_state,
    unseal_sandbox_state,
};
use crate::ratelimit::SandboxRateLimiter;

use super::activity::SandboxActivityCounters;
use super::state::{LocalSandbox, SwitchState};
use super::{ImportedSandboxState, SandboxRegistration, Switch, SwitchError};

impl Switch {
    // ------------------------------------------------------------------------
    // Worker-Authoritative Registration & Lifecycle
    // ------------------------------------------------------------------------

    /// Register a sandbox on this switch (called ONLY by `rvisor-worker`).
    ///
    /// Performs zero host netns/veth setup and returns the sandbox's deterministic
    /// bijective IPv6 address in O(1) time. For a sealed token from another worker,
    /// allowance validity starts at registration on this clock. Time in transit is uncharged.
    pub fn register_sandbox(&self, reg: SandboxRegistration) -> Result<Ipv6Addr, SwitchError> {
        if (reg.network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchError::InvalidConfig(
                "home network_id must not have MESH_ID_BIT set",
            ));
        }
        let now = self.clock.now_ms();
        let ipv6 = self.config.address_config.sandbox_ipv6(reg.job_id);

        let restored = match reg.imported_state {
            Some(ImportedSandboxState::SealedToken(token)) => Some(
                reg.egress_policy
                    .unseal_state(
                        &token,
                        reg.job_id,
                        reg.network_id,
                        &self.config.policy_token_key,
                        now,
                    )
                    .map_err(SwitchError::InvalidStateToken)?,
            ),
            Some(ImportedSandboxState::WorkerHeld(state)) => {
                if state.job_id != reg.job_id || state.network_id != reg.network_id {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::IdentityMismatch,
                    ));
                }
                if state.policy_digest != reg.egress_policy.digest() {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::PolicyMismatch,
                    ));
                }
                Some(state)
            }
            None => None,
        };

        let mut policy_engine = SandboxPolicyEngine::new(reg.egress_policy);
        if let Some(s) = restored {
            policy_engine.import_state(s, now);
        }

        let sb = LocalSandbox {
            migration_source: None,
            job_id: reg.job_id,
            registration_gen: 0,
            tenant_id: reg.tenant_id,
            environment_id: 0,
            network_id: reg.network_id,
            mesh_ids: MeshSet::EMPTY,
            mesh_names: MeshNames::EMPTY,
            epoch: reg.epoch,
            ipv6,
            lease_deadline_ms: reg.lease_deadline_ms,
            lease_expired_notified: false,
            egress_blocks: reg.egress_blocks,
            dedicated_ingress_ips: reg.dedicated_ingress_ips,
            policy_engine,
            tx_limiter: SandboxRateLimiter::new(reg.rate_limits, now),
            rx_limiter: SandboxRateLimiter::new(reg.rate_limits, now),
            egress_bandwidth: Arc::new(EgressBandwidthBucket::new(
                EgressBandwidthLimit::UNLIMITED,
                now,
            )),
            gro: GroTable::default(),
            tcp_dns: TcpDnsTable::new(),
            activity: Arc::new(SandboxActivityCounters::new(now)),
            nic: reg.nic,
            token: None,
            scheduled: false,
        };

        let mut st = self.state.lock().unwrap();
        if st.sandboxes.contains_key(&reg.job_id) {
            return Err(SwitchError::SandboxAlreadyRegistered(reg.job_id));
        }
        if st.pending_move_in.contains_key(&reg.job_id) {
            return Err(SwitchError::MoveInMismatch(
                "sandbox has a prepared move-in; attach it with attach_moved_sandbox",
            ));
        }
        let token = self.register_tx_wake_fd(&mut st, sb.nic.as_ref())?;
        self.insert_sandbox(st, sb, token, None);
        Ok(ipv6)
    }

    /// Atomically replace a registered sandbox's environment scope, private mesh memberships,
    /// and optional DNS-label membership names.
    ///
    /// Accepts either a bare [`MeshSet`] (unnamed memberships) or a [`MeshMemberships`] carrying
    /// ids and optional DNS labels. Label syntax, uniqueness, and length bounds are validated
    /// before mutating any state; on error the sandbox's previous memberships and names are
    /// untouched.
    ///
    /// Membership changes are enforced on the next frame this switch processes; frames already
    /// accepted are delivered. This switch's destination check and its own DNS answers change at
    /// once. Another switch's source check and DNS answers follow within its location TTL of its
    /// last directory lookup or `Moved` notice for the sandbox, and until then its frames are
    /// dropped here.
    pub fn set_mesh_memberships(
        &self,
        job_id: JobId,
        environment_id: u32,
        meshes: impl Into<MeshMemberships>,
    ) -> Result<(), SwitchError> {
        let meshes = meshes.into();
        let validated_names = MeshNames::validate_for(meshes.ids, &meshes.names)
            .map_err(SwitchError::InvalidConfig)?;
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        sb.environment_id = environment_id;
        sb.mesh_ids = meshes.ids;
        sb.mesh_names = validated_names;
        Ok(())
    }

    /// Read a registered sandbox's current environment scope.
    pub fn environment_id(&self, job_id: JobId) -> Option<u32> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.environment_id)
    }

    /// Read a registered sandbox's current private mesh memberships.
    pub fn mesh_memberships(&self, job_id: JobId) -> Option<MeshSet> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.mesh_ids)
    }

    /// Read a registered sandbox's current private mesh membership names, positionally aligned
    /// with [`Self::mesh_memberships`].
    pub fn mesh_membership_names(&self, job_id: JobId) -> Option<Vec<Option<String>>> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.mesh_names.as_slice(sb.mesh_ids.len()).to_vec())
    }

    /// Dynamically set or update the external egress bandwidth cap for a registered sandbox.
    ///
    /// Enforced lock-free on the external egress dataplane (`handle_external_egress`); internal
    /// sandbox-to-sandbox / mesh traffic and edge-ingress replies are unaffected.
    pub fn set_egress_bandwidth_limit(
        &self,
        job_id: JobId,
        limit: EgressBandwidthLimit,
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        sb.egress_bandwidth.set_limit(limit, now);
        Ok(())
    }

    /// Read a registered sandbox's current external egress bandwidth limit.
    pub fn egress_bandwidth_limit(&self, job_id: JobId) -> Option<EgressBandwidthLimit> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.egress_bandwidth.limit())
    }

    /// Obtain a lock-free [`EgressBandwidthHandle`] for a currently registered local sandbox.
    pub fn egress_bandwidth_handle(&self, job_id: JobId) -> Option<EgressBandwidthHandle> {
        let st = self.state.lock().unwrap();
        let sb = st.sandboxes.get(&job_id)?;
        Some(EgressBandwidthHandle::new(
            job_id,
            Arc::clone(&sb.egress_bandwidth),
        ))
    }

    pub(super) fn register_tx_wake_fd(
        &self,
        st: &mut SwitchState,
        nic: &dyn NicPort,
    ) -> Result<Option<Token>, SwitchError> {
        let Some(fd) = nic.tx_wake_fd() else {
            return Ok(None);
        };
        let token = Token(st.next_token);
        self.registry
            .register(&mut SourceFd(&fd), token, Interest::READABLE)
            .map_err(SwitchError::Io)?;
        st.next_token = st.next_token.wrapping_add(1);
        Ok(Some(token))
    }

    /// Insert `sb`, record its registered TX wake token, and mark its `job_id` as settled so
    /// any frames already held for it are delivered via the local path on the next pass.
    pub(super) fn insert_sandbox(
        &self,
        mut st: std::sync::MutexGuard<'_, SwitchState>,
        mut sb: LocalSandbox,
        token: Option<Token>,
        authorized_source: Option<SocketAddr>,
    ) {
        let id = sb.job_id;
        sb.token = token;
        if let Some(token) = token {
            st.tokens.insert(token, id);
            st.kicked.insert(id);
        } else {
            st.polled.insert(id);
        }
        st.next_registration_gen = st.next_registration_gen.wrapping_add(1);
        if st.next_registration_gen == 0 {
            st.next_registration_gen = 1;
        }
        sb.registration_gen = st.next_registration_gen;
        sb.migration_source = authorized_source.map(|source| {
            let until = self
                .clock
                .now_ms()
                .saturating_add(self.config.straggler_grace_ms);
            (source, until)
        });
        st.moving_out.remove(&id);
        st.sandboxes.insert(id, sb);
        drop(st);
        self.on_location_settled(id);
        let _ = self.waker.wake();
    }

    pub(super) fn remove_sandbox(&self, st: &mut SwitchState, id: JobId) -> Option<LocalSandbox> {
        let sb = st.sandboxes.remove(&id)?;
        sb.activity.mark_unregistered();
        let dropped_holds = st.hold_queue.remove_all_for_source(id);
        if dropped_holds > 0 {
            st.stats.location_hold_unregister_drops += dropped_holds as u64;
            self.sync_earliest_hold_deadline(st);
        }
        self.uplink_sandbox_removed(id);
        if let Some(token) = sb.token {
            st.tokens.remove(&token);
            if let Some(fd) = sb.nic.tx_wake_fd() {
                let _ = self.registry.deregister(&mut SourceFd(&fd));
            }
        }
        st.kicked.remove(&id);
        st.polled.remove(&id);
        Some(sb)
    }

    /// Mesh memberships of a sandbox the standby import has just registered, as decoded
    /// and validated from the commit.
    pub(crate) fn set_imported_mesh_memberships(
        &self,
        job_id: JobId,
        environment_id: u32,
        mesh_ids: MeshSet,
        mesh_names: MeshNames,
    ) {
        if let Some(sb) = self.state.lock().unwrap().sandboxes.get_mut(&job_id) {
            sb.environment_id = environment_id;
            sb.mesh_ids = mesh_ids;
            sb.mesh_names = mesh_names;
        }
    }

    /// Unregister a sandbox from this switch, returning its exported learned state.
    pub fn unregister_sandbox(&self, job_id: JobId) -> Option<ExportedSandboxState> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = self.remove_sandbox(&mut st, job_id)?;
        drop(st);
        Some(
            sb.policy_engine
                .export_state(sb.job_id, sb.tenant_id, sb.network_id, now),
        )
    }

    /// Unregister a sandbox from this switch, close its [`crate::SharedMemNicPort`] if backed by
    /// shared memory (marking the ring `STATE_CLOSED`), and return its exported learned state.
    ///
    /// Used by `rvisor-worker` on `detach()` so both locally attached sandboxes and sandboxes
    /// inherited across a live-upgrade switch commit close their rings uniformly.
    pub fn close_and_unregister_sandbox(&self, job_id: JobId) -> Option<ExportedSandboxState> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = self.remove_sandbox(&mut st, job_id)?;
        drop(st);
        if let Some(shm) = sb.nic.as_shm_nic() {
            shm.close();
        }
        Some(
            sb.policy_engine
                .export_state(sb.job_id, sb.tenant_id, sb.network_id, now),
        )
    }

    /// Update a sandbox's monotonic lease deadline (called by `rvisor-worker` on lease renewal).
    pub fn update_lease_deadline(
        &self,
        job_id: JobId,
        new_deadline_ms: u64,
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        sb.lease_deadline_ms = new_deadline_ms;
        if now >= new_deadline_ms {
            if !sb.lease_expired_notified {
                sb.lease_expired_notified = true;
                self.uplink_sandbox_removed(job_id);
            }
        } else {
            sb.lease_expired_notified = false;
            if new_deadline_ms < u64::MAX && self.egress_uplink.get().is_some() {
                let _ = self.waker.wake();
            }
        }
        Ok(())
    }

    /// Notify the attached [`EgressUplink`] about any sandbox whose lease has expired, and return
    /// how long until the earliest remaining finite lease expires.
    pub(super) fn notify_expired_leases(&self, st: &mut SwitchState, now: u64) -> Option<Duration> {
        let uplink = self.egress_uplink.get()?;
        let mut earliest: Option<u64> = None;
        for sb in st.sandboxes.values_mut() {
            if sb.lease_deadline_ms == u64::MAX {
                continue;
            }
            if now >= sb.lease_deadline_ms {
                if !sb.lease_expired_notified {
                    sb.lease_expired_notified = true;
                    uplink.sandbox_removed(sb.job_id);
                }
            } else {
                earliest =
                    Some(earliest.map_or(sb.lease_deadline_ms, |e| e.min(sb.lease_deadline_ms)));
            }
        }
        earliest.map(|d| Duration::from_millis(d.saturating_sub(now)))
    }

    /// Export a sandbox's learned DNS allowances and remembered flow verdicts.
    pub fn export_sandbox_state(&self, job_id: JobId) -> Result<ExportedSandboxState, SwitchError> {
        self.export_sandbox_state_at(job_id, self.clock.now_ms())
    }

    pub(super) fn export_sandbox_state_at(
        &self,
        job_id: JobId,
        now: u64,
    ) -> Result<ExportedSandboxState, SwitchError> {
        let st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        Ok(sb
            .policy_engine
            .export_state(sb.job_id, sb.tenant_id, sb.network_id, now))
    }

    /// Export and seal a sandbox's learned state into an HMAC-SHA256 authenticated opaque token.
    pub fn export_sealed_sandbox_state(&self, job_id: JobId) -> Result<Vec<u8>, SwitchError> {
        let now = self.clock.now_ms();
        let state = self.export_sandbox_state_at(job_id, now)?;
        Ok(seal_sandbox_state(
            &state,
            &self.config.policy_token_key,
            now,
        ))
    }

    /// Import worker-held exported state into an already registered sandbox.
    pub fn import_sandbox_state(
        &self,
        job_id: JobId,
        state: ExportedSandboxState,
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        if state.job_id != sb.job_id || state.network_id != sb.network_id {
            return Err(SwitchError::InvalidStateToken(
                StateTokenError::IdentityMismatch,
            ));
        }
        if state.policy_digest != sb.policy_engine.policy.digest() {
            return Err(SwitchError::InvalidStateToken(
                StateTokenError::PolicyMismatch,
            ));
        }
        sb.policy_engine.import_state(state, now);
        Ok(())
    }

    /// Verify and import an HMAC-SHA256 sealed policy state token into a registered sandbox.
    pub fn import_sealed_sandbox_state(
        &self,
        job_id: JobId,
        token: &[u8],
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        let unsealed = unseal_sandbox_state(
            token,
            sb.job_id,
            sb.network_id,
            &sb.policy_engine.policy.digest(),
            &self.config.policy_token_key,
            now,
        )
        .map_err(SwitchError::InvalidStateToken)?;
        sb.policy_engine.import_state(unsealed, now);
        Ok(())
    }

    /// Evict all cached location entries for a departed worker immediately.
    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        self.state
            .lock()
            .unwrap()
            .location_cache
            .on_worker_departed(worker_id)
    }
}
