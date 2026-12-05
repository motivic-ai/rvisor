//! Zero-teardown in-place sandbox rollback preservation (`sb.rollback(snap)`).
//!
//! When a sandbox rolls back in-place under the exact same [`JobId`], its switch
//! identity (bijective IPv6, `registration_gen`, egress port blocks, dedicated
//! ingress IPs, private mesh memberships & DNS labels, compiled policy and learned
//! DNS allowances, rate limiters, and [`super::SandboxActivityHandle`]) stays intact
//! with zero teardown, while all stale pre-rollback per-flow state (GRO buffers,
//! TCP DNS proxy sessions, remembered egress flow verdicts / partial first-flight
//! buffers, held outbound location/alias frames, queued pre-rollback TX frames, and
//! attached [`super::EgressUplink`] conntrack flows) is cleanly flushed.

use std::net::Ipv6Addr;
use std::sync::Arc;

use mio::unix::SourceFd;
use rvisor_protocol::JobId;

use crate::dns::TcpDnsTable;
use crate::gso::GroTable;
use crate::nic::NicPort;

use super::{Switch, SwitchError};

/// Bounded maximum number of stale pre-rollback TX frames drained from an existing
/// NIC ring during [`Switch::rollback_sandbox_in_place`].
const MAX_ROLLBACK_TX_DRAIN: usize = 4_096;

/// Options controlling [`Switch::rollback_sandbox_in_place`].
pub struct SandboxRollbackOptions {
    /// Optional replacement NIC port if the warden reopened its packet ring across
    /// rollback. When `None`, the existing [`NicPort`] is kept and (if
    /// [`Self::drain_tx_ring`] is `true`) pending pre-rollback TX frames are drained.
    pub new_nic: Option<Arc<dyn NicPort>>,
    /// Discard stale pre-rollback frames queued in the existing TX ring before
    /// resuming post-rollback traffic. Defaults to `true`.
    pub drain_tx_ring: bool,
}

impl Default for SandboxRollbackOptions {
    fn default() -> Self {
        Self {
            new_nic: None,
            drain_tx_ring: true,
        }
    }
}

/// Summary returned by [`Switch::rollback_sandbox_in_place`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxRollbackReport {
    pub job_id: JobId,
    pub ipv6: Ipv6Addr,
    pub registration_gen: u64,
    pub egress_blocks_preserved: usize,
    pub dedicated_ingress_ips_preserved: usize,
    pub mesh_count_preserved: usize,
    pub flushed_policy_flows: usize,
    pub flushed_held_frames: usize,
    pub drained_tx_frames: usize,
    pub uplink_flows_reset: bool,
    pub nic_swapped: bool,
}

impl Switch {
    /// Flush stale pre-rollback per-flow dataplane state for `job_id` while preserving
    /// its switch registration, IPv6 address, egress port blocks, dedicated ingress IPs,
    /// private mesh memberships & DNS names, compiled policy & learned DNS allowances,
    /// and [`super::SandboxActivityHandle`] with zero teardown.
    pub fn rollback_sandbox_in_place(
        &self,
        job_id: JobId,
        opts: SandboxRollbackOptions,
    ) -> Result<SandboxRollbackReport, SwitchError> {
        let (report, nic_swapped) = {
            let mut st = self.state.lock().unwrap();
            if !st.sandboxes.contains_key(&job_id) {
                return Err(SwitchError::SandboxNotFound(job_id));
            }

            // Register the replacement wake fd BEFORE mutating or deregistering the old
            // NIC so an epoll registration error leaves the sandbox completely untouched.
            let new_nic_and_token = match opts.new_nic {
                Some(new_nic) => {
                    let new_token = self.register_tx_wake_fd(&mut st, new_nic.as_ref())?;
                    Some((new_nic, new_token))
                }
                None => None,
            };

            let (
                ipv6,
                registration_gen,
                egress_blocks_preserved,
                dedicated_ingress_ips_preserved,
                mesh_count_preserved,
                flushed_policy_flows,
                drained_tx_frames,
                old_token_and_nic,
                new_token_to_install,
            ) = {
                let sb = st
                    .sandboxes
                    .get_mut(&job_id)
                    .expect("sandbox existence checked above");

                sb.gro = GroTable::default();
                sb.tcp_dns = TcpDnsTable::new();
                let flushed_policy_flows = sb.policy_engine.reset_flows();

                let (drained_tx_frames, old_token_and_nic, new_token_to_install) =
                    if let Some((new_nic, new_token)) = new_nic_and_token {
                        let old_nic = std::mem::replace(&mut sb.nic, new_nic);
                        let old_token = std::mem::replace(&mut sb.token, new_token);
                        (0, Some((old_token, old_nic)), Some(new_token))
                    } else if opts.drain_tx_ring {
                        let mut drained = 0usize;
                        let mut batch = Vec::with_capacity(64);
                        while drained < MAX_ROLLBACK_TX_DRAIN {
                            batch.clear();
                            let take = (MAX_ROLLBACK_TX_DRAIN - drained).min(64);
                            let n = sb.nic.tx_dequeue_batch(&mut batch, take);
                            if n == 0 {
                                break;
                            }
                            drained += n;
                        }
                        (drained, None, None)
                    } else {
                        (0, None, None)
                    };

                (
                    sb.ipv6,
                    sb.registration_gen,
                    sb.egress_blocks.len(),
                    sb.dedicated_ingress_ips.len(),
                    sb.mesh_ids.len(),
                    flushed_policy_flows,
                    drained_tx_frames,
                    old_token_and_nic,
                    new_token_to_install,
                )
            };

            let nic_swapped = if let Some((old_token, old_nic)) = old_token_and_nic {
                if let Some(tok) = old_token {
                    st.tokens.remove(&tok);
                    if let Some(fd) = old_nic.tx_wake_fd() {
                        let _ = self.registry.deregister(&mut SourceFd(&fd));
                    }
                }
                st.kicked.remove(&job_id);
                st.polled.remove(&job_id);
                match new_token_to_install.flatten() {
                    Some(tok) => {
                        st.tokens.insert(tok, job_id);
                        st.kicked.insert(job_id);
                    }
                    None => {
                        st.polled.insert(job_id);
                    }
                }
                true
            } else {
                false
            };

            let flushed_held_frames = st.hold_queue.remove_all_for_source(job_id);
            if flushed_held_frames > 0 {
                self.sync_earliest_hold_deadline(&st);
            }

            // Notify attached uplink while holding `st`, matching the exact calling
            // contract of `EgressUplink::sandbox_removed`.
            let uplink_flows_reset = if let Some(uplink) = self.egress_uplink.get() {
                uplink.sandbox_reset_flows(job_id);
                true
            } else {
                false
            };

            st.stats.sandbox_rollbacks_in_place += 1;

            let report = SandboxRollbackReport {
                job_id,
                ipv6,
                registration_gen,
                egress_blocks_preserved,
                dedicated_ingress_ips_preserved,
                mesh_count_preserved,
                flushed_policy_flows,
                flushed_held_frames,
                drained_tx_frames,
                uplink_flows_reset,
                nic_swapped,
            };
            (report, nic_swapped)
        };

        if nic_swapped {
            let _ = self.waker.wake();
        }
        Ok(report)
    }
}

#[cfg(test)]
#[path = "rollback_test.rs"]
mod tests;
