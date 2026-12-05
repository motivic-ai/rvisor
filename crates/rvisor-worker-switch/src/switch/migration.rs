use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use crate::dns::TcpDnsTable;
use crate::egress_throttle::{EgressBandwidthBucket, EgressBandwidthLimit};
use crate::gso::{GroTable, segment_tcp_gso};
use crate::location::{LocationEntry, MESH_ID_BIT, MeshMemberships, MeshNames};
use crate::nic::{NicFrame, NicFrameFlags};
use crate::policy::{
    SandboxPolicyEngine, StateTokenError, seal_sandbox_state, unseal_sandbox_state,
};
use crate::ratelimit::SandboxRateLimiter;
use crate::tunnel::{TunnelFlags, TunnelMessageType};

use super::activity::SandboxActivityCounters;
use super::state::{LocalSandbox, MovingOutEntry, PendingMoveIn};
use super::{
    ImportedSandboxState, MoveInSummary, MoveOutSummary, SandboxRegistration, Switch, SwitchError,
};

impl Switch {
    // ------------------------------------------------------------------------
    // Live Migration Cutover (Package L4)
    // ------------------------------------------------------------------------

    /// Source-side live-migration cutover:
    ///
    /// 1. Drains unconsumed RX frames from `rx_consumer_idx` onward (never re-sending
    ///    frames `< rx_consumer_idx` that the freezing source warden already processed).
    /// 2. Forwards drained frames over the tunnel to `target_addr` stamped with `new_epoch`.
    /// 3. Exports switch-learned DNS allowances & flow verdicts (plus sealed HMAC token).
    /// 4. Installs a bounded straggler-forwarding entry for `straggler_grace_ms` so late
    ///    packets are forwarded to `target_addr` and trigger `Moved` replies to peers/edges.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_move_out(
        &self,
        job_id: JobId,
        rx_consumer_idx: u64,
        target_worker_id: WorkerId,
        target_addr: SocketAddr,
        target_region_id: u16,
        new_epoch: PlacementEpoch,
    ) -> Result<MoveOutSummary, SwitchError> {
        let now = self.clock.now_ms();

        // Remove sandbox and extract its unconsumed RX frames + policy state under lock.
        let (drained, exported_state, network_id, sandbox_ipv6) = {
            let mut st = self.state.lock().unwrap();
            let current_epoch = st
                .sandboxes
                .get(&job_id)
                .ok_or(SwitchError::SandboxNotFound(job_id))?
                .epoch;
            if new_epoch <= current_epoch {
                return Err(SwitchError::StaleEpoch {
                    current: current_epoch,
                    requested: new_epoch,
                });
            }

            let mut sb = self.remove_sandbox(&mut st, job_id).unwrap();

            // Flush any pending GRO buckets into the RX ring first so they receive
            // sequence numbers >= rx_consumer_idx and are not lost.
            let mut gro_flushed = Vec::new();
            sb.gro.flush_all(&mut gro_flushed);
            if !gro_flushed.is_empty() {
                sb.nic.rx_enqueue_batch(&gro_flushed);
            }

            let drained = sb.nic.drain_rx_from(rx_consumer_idx);
            let exported =
                sb.policy_engine
                    .export_state(sb.job_id, sb.tenant_id, sb.network_id, now);
            let tenant_id = sb.tenant_id;
            let environment_id = sb.environment_id;
            let net_id = sb.network_id;
            let mesh_ids = sb.mesh_ids;

            st.moving_out.insert(
                job_id,
                MovingOutEntry {
                    migration_source: sb.migration_source,
                    tenant_id,
                    environment_id,
                    network_id: net_id,
                    mesh_ids,
                    target_worker_id,
                    target_addr,
                    target_region_id,
                    new_epoch,
                    grace_until_ms: now.saturating_add(self.config.straggler_grace_ms),
                },
            );
            st.location_cache.upsert(
                LocationEntry {
                    job_id,
                    worker_id: target_worker_id,
                    worker_addr: target_addr,
                    region_id: target_region_id,
                    epoch: new_epoch,
                    tenant_id,
                    environment_id,
                    network_id: net_id,
                    mesh_ids,
                },
                now,
            );
            st.stats.move_out_drained_frames += drained.len() as u64;

            (drained, exported, net_id, sb.ipv6)
        };

        // Forward all drained frames to target switch stamped with `new_epoch`.
        for frame in &drained {
            let mut tunnel_flags = TunnelFlags::NONE;
            if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
                tunnel_flags = TunnelFlags::CONTROL_ENDPOINT;
            } else if frame
                .header
                .flags
                .contains(NicFrameFlags::DEDICATED_INGRESS)
            {
                tunnel_flags = TunnelFlags::DEDICATED_INGRESS;
            } else if let Some(ip) = frame.payload.first_chunk::<40>()
                && ip[0] >> 4 == 6
                && ip[8..14] == self.config.address_config.edge_ingress_prefix
                && ip[24..40] == sandbox_ipv6.octets()
            {
                tunnel_flags = TunnelFlags::EDGE_INGRESS;
            }

            let segments = if frame.header.flags.is_gso() || frame.header.gso_mss > 0 {
                segment_tcp_gso(frame)
            } else {
                vec![frame.payload.clone()]
            };

            for seg in segments {
                if let Err(e) = self.send_tunnel_packet(
                    target_addr,
                    TunnelMessageType::Data,
                    tunnel_flags,
                    network_id,
                    job_id,
                    target_region_id,
                    new_epoch,
                    &seg,
                ) {
                    self.flush_tunnel_tx();
                    return Err(e);
                }
            }
        }
        self.flush_tunnel_tx();

        let sealed_state_token =
            seal_sandbox_state(&exported_state, &self.config.policy_token_key, now);

        Ok(MoveOutSummary {
            drained_frames: drained.len(),
            exported_state,
            sealed_state_token,
        })
    }

    /// Target-side cutover preparation: starts buffering inbound frames for
    /// `(job_id, expected_epoch)` before the target warden attaches, preserving
    /// the sandbox's `environment_id`, `mesh_ids`, and optional DNS-label membership
    /// names so inbound mesh frames are validated and buffered and the environment
    /// and names travel across attach.
    ///
    /// Accepts either a bare [`MeshSet`] (unnamed memberships) or a [`MeshMemberships`]
    /// carrying ids and optional DNS labels. Label syntax, uniqueness, and length bounds
    /// are validated before mutating any state; on error no pending move-in entry is
    /// inserted or modified.
    pub fn prepare_move_in(
        &self,
        job_id: JobId,
        expected_epoch: PlacementEpoch,
        network_id: u64,
        environment_id: u32,
        meshes: impl Into<MeshMemberships>,
        authorized_source: Option<SocketAddr>,
    ) -> Result<(), SwitchError> {
        if (network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchError::InvalidConfig(
                "home network_id must not have MESH_ID_BIT set",
            ));
        }
        let meshes = meshes.into();
        let validated_names = MeshNames::validate_for(meshes.ids, &meshes.names)
            .map_err(SwitchError::InvalidConfig)?;
        let mut st = self.state.lock().unwrap();
        if st.sandboxes.contains_key(&job_id) {
            return Err(SwitchError::SandboxAlreadyRegistered(job_id));
        }
        st.pending_move_in.insert(
            job_id,
            PendingMoveIn {
                expected_epoch,
                environment_id,
                network_id,
                mesh_ids: meshes.ids,
                mesh_names: validated_names,
                authorized_source,
                buffered: VecDeque::new(),
                cap: self.config.target_move_buffer_cap,
            },
        );
        Ok(())
    }

    /// Target-side cutover attach: registers the moved sandbox atomically and
    /// delivers all buffered frames in exact arrival order with zero double delivery.
    pub fn attach_moved_sandbox(
        &self,
        reg: SandboxRegistration,
    ) -> Result<MoveInSummary, SwitchError> {
        if (reg.network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchError::InvalidConfig(
                "home network_id must not have MESH_ID_BIT set",
            ));
        }
        let job_id = reg.job_id;
        let now = self.clock.now_ms();
        let ipv6 = self.config.address_config.sandbox_ipv6(job_id);
        let policy_digest = reg.egress_policy.digest();

        // Validate imported state before mutating pending buffer.
        let restored = match reg.imported_state {
            Some(ImportedSandboxState::SealedToken(token)) => {
                let state = unseal_sandbox_state(
                    &token,
                    job_id,
                    reg.network_id,
                    &policy_digest,
                    &self.config.policy_token_key,
                    now,
                )
                .map_err(SwitchError::InvalidStateToken)?;
                Some(state)
            }
            Some(ImportedSandboxState::WorkerHeld(state)) => {
                if state.job_id != job_id || state.network_id != reg.network_id {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::IdentityMismatch,
                    ));
                }
                if state.policy_digest != policy_digest {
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

        let mut st = self.state.lock().unwrap();
        if st.sandboxes.contains_key(&job_id) {
            return Err(SwitchError::SandboxAlreadyRegistered(job_id));
        }
        let pending = st
            .pending_move_in
            .get(&job_id)
            .ok_or(SwitchError::MoveInNotPrepared(job_id))?;
        if pending.expected_epoch != reg.epoch {
            return Err(SwitchError::MoveInMismatch(
                "registration epoch does not match prepared move-in epoch",
            ));
        }
        if pending.network_id != reg.network_id {
            return Err(SwitchError::MoveInMismatch(
                "registration network_id does not match prepared move-in network_id",
            ));
        }

        let token = self.register_tx_wake_fd(&mut st, reg.nic.as_ref())?;
        let pending = st.pending_move_in.remove(&job_id).unwrap();
        let buffered_vec: Vec<NicFrame> = pending.buffered.into_iter().collect();

        let delivered = if now < reg.lease_deadline_ms && !buffered_vec.is_empty() {
            reg.nic.rx_enqueue_batch(&buffered_vec)
        } else {
            if now >= reg.lease_deadline_ms {
                st.stats.lease_fenced_drops += buffered_vec.len() as u64;
            }
            0
        };
        st.stats.move_in_delivered_frames += delivered as u64;

        let activity = Arc::new(SandboxActivityCounters::new(now));
        let delivered_user_frames = buffered_vec
            .iter()
            .take(delivered)
            .filter(|f| !f.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT))
            .count();
        if delivered_user_frames > 0 {
            activity.record_rx(now, delivered_user_frames as u64);
        }

        let sb = LocalSandbox {
            migration_source: None,
            job_id,
            registration_gen: 0,
            tenant_id: reg.tenant_id,
            environment_id: pending.environment_id,
            network_id: reg.network_id,
            mesh_ids: pending.mesh_ids,
            mesh_names: pending.mesh_names,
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
            activity,
            nic: reg.nic,
            token: None,
            scheduled: false,
        };
        self.insert_sandbox(st, sb, token, pending.authorized_source);

        Ok(MoveInSummary {
            sandbox_ipv6: ipv6,
            delivered_buffered_frames: delivered,
        })
    }
}
