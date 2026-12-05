use std::collections::HashSet;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};

use crate::location::{LocationEntry, MeshNames, MeshSet};
use crate::nic::NicPort;
use crate::policy::{DedicatedIngressIp, EgressBlock, EgressPolicy, seal_sandbox_state};
use crate::ratelimit::RateLimits;

use super::Switch;

pub(crate) struct UpgradeSandboxSnapshot {
    pub(crate) job_id: JobId,
    pub(crate) registration_gen: u64,
    pub(crate) tenant_id: ProjectId,
    pub(crate) environment_id: u32,
    pub(crate) network_id: u64,
    pub(crate) mesh_ids: MeshSet,
    pub(crate) mesh_names: MeshNames,
    pub(crate) epoch: PlacementEpoch,
    pub(crate) remaining_lease_ms: u64,
    pub(crate) egress_blocks: Vec<EgressBlock>,
    pub(crate) dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    pub(crate) egress_policy: EgressPolicy,
    pub(crate) rate_limits: RateLimits,
    pub(crate) sealed_state_token: Vec<u8>,
    pub(crate) shm_nic: Option<Arc<dyn NicPort>>,
}

pub(crate) struct UpgradePrepareSnapshot {
    pub(crate) sandboxes: Vec<UpgradeSandboxSnapshot>,
    pub(crate) location_entries: Vec<(LocationEntry, u64)>,
}

pub(crate) struct UpgradeSandboxCommitDelta {
    pub(crate) job_id: JobId,
    pub(crate) registration_gen: u64,
    pub(crate) environment_id: u32,
    pub(crate) mesh_ids: MeshSet,
    pub(crate) mesh_names: MeshNames,
    pub(crate) remaining_lease_ms: u64,
    pub(crate) sealed_state_token: Vec<u8>,
    pub(crate) shm_cursors: Option<(u64, u64)>,
}

pub(crate) struct UpgradeCommitSnapshot {
    pub(crate) sandboxes: Vec<UpgradeSandboxCommitDelta>,
    pub(crate) location_entries: Vec<(LocationEntry, u64)>,
}

impl Switch {
    // ------------------------------------------------------------------------
    // Internal Live-Upgrade Handover Hooks (M8, consumed by `crate::upgrade`)
    // ------------------------------------------------------------------------

    pub(crate) fn policy_token_key(&self) -> &[u8; 32] {
        &self.config.policy_token_key
    }

    pub(crate) fn tunnel_handover_socket(&self) -> Option<BorrowedFd<'_>> {
        self.transport.handover_socket()
    }

    pub(crate) fn snapshot_for_upgrade(&self) -> UpgradePrepareSnapshot {
        let now = self.clock.now_ms();
        let st = self.state.lock().unwrap();
        let mut sandboxes: Vec<UpgradeSandboxSnapshot> = st
            .sandboxes
            .values()
            .map(|sb| {
                let exported =
                    sb.policy_engine
                        .export_state(sb.job_id, sb.tenant_id, sb.network_id, now);
                let sealed_state_token =
                    seal_sandbox_state(&exported, &self.config.policy_token_key, now);
                let shm_nic = sb.nic.as_shm_nic().map(|_| Arc::clone(&sb.nic));
                UpgradeSandboxSnapshot {
                    job_id: sb.job_id,
                    registration_gen: sb.registration_gen,
                    tenant_id: sb.tenant_id,
                    environment_id: sb.environment_id,
                    network_id: sb.network_id,
                    mesh_ids: sb.mesh_ids,
                    mesh_names: sb.mesh_names.clone(),
                    epoch: sb.epoch,
                    remaining_lease_ms: sb.lease_deadline_ms.saturating_sub(now),
                    egress_blocks: sb.egress_blocks.clone(),
                    dedicated_ingress_ips: sb.dedicated_ingress_ips.clone(),
                    egress_policy: sb.policy_engine.policy.clone(),
                    rate_limits: sb.tx_limiter.limits(),
                    sealed_state_token,
                    shm_nic,
                }
            })
            .collect();
        sandboxes.sort_by_key(|s| (s.job_id.shard, s.job_id.sequence));
        let location_entries = st.location_cache.export_fresh(now);
        UpgradePrepareSnapshot {
            sandboxes,
            location_entries,
        }
    }

    pub(crate) fn retire_for_upgrade_commit(
        &self,
    ) -> Result<UpgradeCommitSnapshot, crate::shm_nic::ShmNicError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let mut ids: Vec<JobId> = st.sandboxes.keys().copied().collect();
        ids.sort_by_key(|id| (id.shard, id.sequence));

        let mut deltas = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(mut sb) = self.remove_sandbox(&mut st, id) else {
                continue;
            };
            // Flush any buffered GRO buckets into the RX ring before detaching so no
            // coalesced segments are lost across the switch swap.
            let mut gro_flushed = Vec::new();
            sb.gro.flush_all(&mut gro_flushed);
            if !gro_flushed.is_empty() && now < sb.lease_deadline_ms {
                sb.nic.rx_enqueue_batch(&gro_flushed);
            }

            let exported =
                sb.policy_engine
                    .export_state(sb.job_id, sb.tenant_id, sb.network_id, now);
            let sealed_state_token =
                seal_sandbox_state(&exported, &self.config.policy_token_key, now);
            let shm_cursors = if let Some(shm) = sb.nic.as_shm_nic() {
                Some(shm.detach_for_handover()?)
            } else {
                None
            };
            deltas.push(UpgradeSandboxCommitDelta {
                job_id: sb.job_id,
                registration_gen: sb.registration_gen,
                environment_id: sb.environment_id,
                mesh_ids: sb.mesh_ids,
                mesh_names: sb.mesh_names,
                remaining_lease_ms: sb.lease_deadline_ms.saturating_sub(now),
                sealed_state_token,
                shm_cursors,
            });
        }

        let location_entries = st.location_cache.export_fresh(now);
        st.moving_out.clear();
        st.pending_move_in.clear();
        drop(st);

        // Mark this retired switch stopped and discard any buffered settles so late callbacks on
        // a still-alive `Arc<Switch>` cannot grow `settled_waiters`.
        self.stop.store(true, Ordering::Release);
        {
            let mut settled = self
                .settled_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            settled.keys = HashSet::new();
            settled.overflowed = false;
            self.has_settled_waiters.store(false, Ordering::Release);
        }

        Ok(UpgradeCommitSnapshot {
            sandboxes: deltas,
            location_entries,
        })
    }

    pub(crate) fn install_upgraded_location_entries(
        &self,
        entries: &[(LocationEntry, u64)],
        anchor_ms: u64,
    ) {
        let mut st = self.state.lock().unwrap();
        for &(entry, remaining_ttl_ms) in entries {
            st.location_cache
                .upsert_with_remaining_ttl(entry, remaining_ttl_ms, anchor_ms);
        }
    }
}
