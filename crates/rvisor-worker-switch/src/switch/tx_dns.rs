use std::cell::{Cell, RefCell};
use std::net::IpAddr;

use rvisor_protocol::{JobId, ProjectId};

use crate::dns::{DnsProxy, build_udp_dns_reply};
use crate::hold::{HeldItem, HeldPayload, HoldKey};
use crate::nic::NicFrame;

use super::Switch;
use super::state::{HeldUdpDns, MAX_HOLD_DEADLINE_MS};

impl Switch {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_udp_dns_query(
        &self,
        src_id: JobId,
        src_gen: u64,
        dns_server_ip: IpAddr,
        client_ip: IpAddr,
        client_port: u16,
        query_offset: usize,
        query_len: usize,
        frame: NicFrame,
        now: u64,
        mut held: Option<HeldUdpDns<'_>>,
    ) -> bool {
        let allow_pending = match &held {
            None => self.config.location_hold_ms > 0,
            Some(HeldUdpDns::Settled { deadline_ms, .. }) => now < *deadline_ms,
            Some(HeldUdpDns::Expired) => false,
        };
        let is_settled = matches!(held, Some(HeldUdpDns::Settled { .. }));
        let is_expired = matches!(held, Some(HeldUdpDns::Expired));
        let is_held = held.is_some();

        let (tenant_id, network_id, policy, environment_id, mesh_ids, mesh_names) = {
            let mut st = self.state.lock().unwrap();
            let Some(sb) = st
                .sandboxes
                .get(&src_id)
                .filter(|sb| sb.registration_gen == src_gen)
            else {
                if let Some(h) = held.take() {
                    if let HeldUdpDns::Settled { guard, .. } = h {
                        guard.finish(&mut st);
                    }
                    st.stats.location_hold_unregister_drops += 1;
                }
                return false;
            };
            if now >= sb.lease_deadline_ms {
                if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
                    guard.finish(&mut st);
                }
                st.stats.lease_fenced_drops += 1;
                return false;
            }
            (
                sb.tenant_id,
                sb.network_id,
                sb.policy_engine.policy.clone(),
                sb.environment_id,
                sb.mesh_ids,
                sb.mesh_names.clone(),
            )
        };

        let proxy = DnsProxy {
            address_config: &self.config.address_config,
            aliases: self.aliases.as_ref(),
            upstream: self.upstream_dns.as_ref(),
        };

        let first_pending: RefCell<Option<HoldKey>> = RefCell::new(None);
        let query_wire = &frame.payload[query_offset..query_offset + query_len];
        let outcome = proxy.handle_query_with_pending(
            query_wire,
            Some(src_id),
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            &mesh_names,
            &policy,
            now,
            allow_pending,
            |id| {
                if allow_pending {
                    self.resolve_sandbox_network_or_pending(id, src_id, now, |pending_id| {
                        let mut slot = first_pending.borrow_mut();
                        if slot.is_none() {
                            *slot = Some(HoldKey::Location(pending_id));
                        }
                    })
                } else {
                    self.resolve_sandbox_network(id, src_id, now)
                }
            },
            |pending_net, pending_alias| {
                let mut slot = first_pending.borrow_mut();
                if slot.is_none() {
                    *slot = Some(HoldKey::Alias {
                        network_id: pending_net,
                        alias: pending_alias.to_owned(),
                    });
                }
            },
        );

        let pending_key = first_pending.into_inner();
        if allow_pending
            && !outcome.ambiguous_alias
            && let Some(wait_key) = pending_key
        {
            // Discard this pass's outcome (internal-name queries have no side effects in DnsProxy)
            // and hold (or re-hold) the query waiting on the first pending alias or location key.
            let mut st = self.state.lock().unwrap();
            let same_sb = st
                .sandboxes
                .get(&src_id)
                .is_some_and(|sb| sb.registration_gen == src_gen);
            if !same_sb {
                if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
                    guard.finish(&mut st);
                    st.stats.location_hold_unregister_drops += 1;
                }
                return false;
            }
            if now >= st.sandboxes[&src_id].lease_deadline_ms {
                if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
                    guard.finish(&mut st);
                }
                st.stats.lease_fenced_drops += 1;
                return false;
            }
            return match held.take() {
                Some(HeldUdpDns::Settled {
                    guard,
                    waiting_on: prev_wait_key,
                    deadline_ms,
                }) => {
                    let same_dst = wait_key == prev_wait_key;
                    guard.rehold(
                        &mut st,
                        HeldItem {
                            src_id,
                            src_gen,
                            waiting_on: wait_key,
                            deadline_ms,
                            frame,
                            payload: HeldPayload::UdpDns {
                                dns_server_ip,
                                client_ip,
                                client_port,
                                query_offset,
                                query_len,
                            },
                        },
                        same_dst,
                    );
                    same_dst
                }
                None => {
                    let deadline_ms = now
                        .saturating_add(self.config.location_hold_ms)
                        .min(MAX_HOLD_DEADLINE_MS);
                    if st.hold_queue.push_new(HeldItem {
                        src_id,
                        src_gen,
                        waiting_on: wait_key,
                        deadline_ms,
                        frame,
                        payload: HeldPayload::UdpDns {
                            dns_server_ip,
                            client_ip,
                            client_port,
                            query_offset,
                            query_len,
                        },
                    }) {
                        st.stats.location_held_frames += 1;
                        self.sync_earliest_hold_deadline(&st);
                    } else {
                        st.stats.location_hold_overflow_drops += 1;
                    }
                    false
                }
                Some(HeldUdpDns::Expired) => unreachable!("allow_pending is false for Expired"),
            };
        }

        let reply_pkt = build_udp_dns_reply(
            dns_server_ip,
            client_ip,
            client_port,
            &outcome.response_wire,
        );

        let mut st = self.state.lock().unwrap();
        if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
            guard.finish(&mut st);
        }
        let same_sb = st
            .sandboxes
            .get(&src_id)
            .is_some_and(|sb| sb.registration_gen == src_gen);
        if !same_sb {
            if is_held {
                st.stats.location_hold_unregister_drops += 1;
            }
            return false;
        }
        if now >= st.sandboxes[&src_id].lease_deadline_ms {
            st.stats.lease_fenced_drops += 1;
            return false;
        }
        st.stats.dns_queries_handled += 1;
        if outcome.ambiguous_alias {
            st.stats.dns_ambiguous_alias += 1;
        }
        if is_settled {
            st.stats.location_hold_released += 1;
        } else if is_expired {
            st.stats.location_hold_expired_drops += 1;
        }
        let sb = st.sandboxes.get_mut(&src_id).unwrap();
        for allowance in outcome.learned_allowances {
            sb.policy_engine.record_learned_allowance(
                allowance.dst_ip,
                &allowance.domain,
                allowance.expires_at_ms,
            );
        }
        if let Some(pkt) = reply_pkt {
            let _ = sb.nic.rx_enqueue(NicFrame::new_ip(pkt));
        }
        false
    }

    pub(super) fn handle_tcp_dns_packet(
        &self,
        src_id: JobId,
        tenant_id: ProjectId,
        network_id: u64,
        parsed: &crate::address::ParsedIpPacket,
        raw_pkt: &[u8],
        now: u64,
    ) {
        let (policy, environment_id, mesh_ids, mesh_names) = {
            let st = self.state.lock().unwrap();
            let Some(sb) = st.sandboxes.get(&src_id) else {
                return;
            };
            (
                sb.policy_engine.policy.clone(),
                sb.environment_id,
                sb.mesh_ids,
                sb.mesh_names.clone(),
            )
        };

        let proxy = DnsProxy {
            address_config: &self.config.address_config,
            aliases: self.aliases.as_ref(),
            upstream: self.upstream_dns.as_ref(),
        };

        // Temporarily take tcp_dns table so `resolve_sandbox_network` can query switch state without deadlocking.
        let mut tcp_dns = {
            let mut st = self.state.lock().unwrap();
            let Some(sb) = st.sandboxes.get_mut(&src_id) else {
                return;
            };
            std::mem::take(&mut sb.tcp_dns)
        };

        let allow_pending = self.config.location_hold_ms > 0;
        let had_pending = Cell::new(false);
        let outcome = tcp_dns.handle_tcp_packet_with_pending(
            parsed,
            raw_pkt,
            &proxy,
            Some(src_id),
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            &mesh_names,
            &policy,
            now,
            allow_pending,
            |id| {
                if allow_pending {
                    self.resolve_sandbox_network_or_pending(id, src_id, now, |_| {
                        had_pending.set(true);
                    })
                } else {
                    self.resolve_sandbox_network(id, src_id, now)
                }
            },
            |_, _| {
                if allow_pending {
                    had_pending.set(true);
                }
            },
            || allow_pending && had_pending.replace(false),
        );

        let mut st = self.state.lock().unwrap();
        if !outcome.replies.is_empty() {
            st.stats.dns_queries_handled += 1;
        }
        st.stats.dns_ambiguous_alias += outcome.ambiguous_aliases;
        st.stats.dns_pending_servfail += outcome.pending_servfails;
        let Some(sb) = st.sandboxes.get_mut(&src_id) else {
            return;
        };
        sb.tcp_dns = tcp_dns;
        for allowance in outcome.learned_allowances {
            sb.policy_engine.record_learned_allowance(
                allowance.dst_ip,
                &allowance.domain,
                allowance.expires_at_ms,
            );
        }
        if now < sb.lease_deadline_ms {
            for pkt in outcome.replies {
                let _ = sb.nic.rx_enqueue(NicFrame::new_ip(pkt));
            }
        } else if !outcome.replies.is_empty() {
            st.stats.lease_fenced_drops += outcome.replies.len() as u64;
        }
    }
}
